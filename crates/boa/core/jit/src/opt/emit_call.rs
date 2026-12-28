//! T2 MIR lowering for function calls, constructors, object/array/string literals,
//! `Math.*` intrinsics, inline `Array.prototype.push`/`pop`, and `RegExp.prototype.exec`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{
    ARRAY_FLAGS_OFFSET, ELEMENTS_CAPACITY_OFFSET, OBJECT_ELEMENTS_OFFSET, OBJECT_FLAGS_OFFSET,
    ObjectFlags, RuntimeFn, call_state,
};
use boa_mir::{
    BitOp, CallTarget, ConstVal, FieldKind, FloatCmp, IntCmp, IntrinsicOp, ObjKindTest, OnOverflow,
    Op, ProtectorId, Repr, Terminator, TypeSet, ValueId,
};
use rustc_hash::FxHashMap;

use boa_core::heap::TracedValue;
use boa_core::object::elements::elements_shape_word;
use boa_core::object::protectors::ProtectorKind;
use boa_core::vm::opcode::{IndexOperand, Instruction, RegisterOperand};

use super::graph::{BuildFailure, DecodedInst, GraphCtx};
use super::inline::{CtorSnap, InlineOutcome};
use super::snapshot::{ENV_PARAM_IDX, MathIntrinsic, u32_off};

impl GraphCtx {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_call_reg(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        args_start: RegisterOperand,
        argument_count: IndexOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
        block_tail: &[DecodedInst],
    ) -> Result<bool, BuildFailure> {
        let argc = usize::from(argument_count);
        let start = usize::from(args_start);
        if start + argc > self.frame.reg_count {
            return Err(BuildFailure::Unsupported);
        }

        // Fast path 0: single-pass fused polymorphic `ProtoLoad + CallReg` dispatch (`TestShape`
        // directly drives inlining + GVN receiver-shape propagation into each inlined body).
        if let Some(pending) = self.frame.pending_poly_method.take() {
            if pending.dst == usize::from(func) && pending.recv_reg == usize::from(this_reg) {
                match self.try_emit_fused_poly_method_call(
                    dst,
                    pending,
                    (start, argc),
                    (pc, next_pc),
                )? {
                    InlineOutcome::Continued => return Ok(false),
                    InlineOutcome::Terminated => return Ok(true),
                    InlineOutcome::NotInlined => return Err(BuildFailure::Unsupported),
                }
            }
            return Err(BuildFailure::Unsupported);
        }

        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (cstate, ctarget) = self
            .frame
            .snap
            .call_entries
            .get(usize::from(slot))
            .copied()
            .unwrap_or((call_state::UNINITIALIZED, None));
        if cstate == call_state::UNINITIALIZED {
            if self.can_soft_deopt_cold() {
                return self.emit_cold_unreached_or_needs_fb(pc);
            }
            if !((self.frame.snap.invocation_count >= 32 || self.frame.snap.profiler_ticks >= 512)
                && !self.in_osr_tail
                && !self.in_inline_ctor())
            {
                return Err(BuildFailure::NeedsFeedback);
            }
            // Mature hot function whose entry/header call site never populated call feedback:
            // fall through to safepoint `CallJs` instead of stalling in `NeedsFeedback` forever.
        }

        if cstate == call_state::MONOMORPHIC_FN
            && let Some(target_cell) = ctarget
        {
            // Fast path 1: hardware-lowered `Math.*` intrinsics.
            if let Some((math_op, _)) = self
                .frame
                .snap
                .math_fns
                .iter()
                .copied()
                .find(|&(_, cell)| cell == target_cell)
            {
                self.emit_math_intrinsic(math_op, dst, func, target_cell, (start, argc), fs)?;
                return Ok(false);
            }

            // Fast path 1b: inline `Array.prototype.push(v)` (1 arg) with cold slow-path fallback.
            if argc == 1
                && self.frame.snap.array_push_fn == Some(target_cell)
                && !self.in_inline_ctor()
            {
                self.emit_inline_array_push(dst, this_reg, func, start, target_cell, fs, next_pc)?;
                return Ok(false);
            }

            // Fast path 1c: inline `Array.prototype.pop()` (0 args) with cold fallback.
            if argc == 0
                && self.frame.snap.array_pop_fn == Some(target_cell)
                && !self.in_inline_ctor()
            {
                self.emit_inline_array_pop(dst, this_reg, func, target_cell, fs, next_pc)?;
                return Ok(false);
            }

            // Fast path 1d: allocation-free `RegExp.prototype.exec(s)` when match result is only
            // compared against `null` / tested for truthiness, or direct TLAB-backed `RegExpExec`
            // bypassing `CallGeneric` trampoline miss and `NativeFunctionObject` downcast.
            if argc == 1
                && self.frame.snap.regexp_exec_fn == Some(target_cell)
                && !self.in_inline_ctor()
            {
                self.is_pure_read_only = false;
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let this_val = self.reg_val(this_reg);
                let input_val = self.frame.state[start];
                let ret = if is_result_only_null_or_bool_tested(
                    block_tail,
                    dst,
                    &self.frame.live_in,
                    self.frame.reg_count,
                ) {
                    self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::ToBoolean, vec![this_val, input_val]),
                        Some(after_fs),
                    )
                } else {
                    let skip_g0 = i32::from(
                        self.frame.inline_frame.is_none() && self.no_group0_exec_pcs.contains(&pc),
                    );
                    let flags_val = self.c_val(ConstVal::Raw(RawValue::from_i32(skip_g0)));
                    self.b.emit_val(
                        Op::CallRuntime(
                            RuntimeFn::RegExpExec,
                            vec![this_val, input_val, flags_val],
                        ),
                        Some(after_fs),
                    )
                };
                self.set_reg(dst, ret, TypeSet::ANY_JS);
                return Ok(false);
            }

            // Fast path 1d-2: dedicated zero-allocation `RegExp.prototype.test(s)`.
            if argc == 1
                && self.frame.snap.regexp_test_fn == Some(target_cell)
                && !self.in_inline_ctor()
            {
                self.is_pure_read_only = false;
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let this_val = self.reg_val(this_reg);
                let input_val = self.frame.state[start];
                let ret = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::RegExpTest, vec![this_val, input_val]),
                    Some(after_fs),
                );
                self.set_reg(dst, ret, TypeSet::BOOL);
                return Ok(false);
            }

            // Fast path 1d-3: dedicated `String.prototype.{startsWith, endsWith, slice, indexOf, includes}` helpers.
            if (1..=2).contains(&argc) && !self.in_inline_ctor() {
                let str_rt = if self.frame.snap.string_starts_with_fn == Some(target_cell) {
                    Some((RuntimeFn::StringStartsWith, TypeSet::BOOL))
                } else if self.frame.snap.string_ends_with_fn == Some(target_cell) {
                    Some((RuntimeFn::StringEndsWith, TypeSet::BOOL))
                } else if self.frame.snap.string_slice_fn == Some(target_cell) {
                    Some((RuntimeFn::StringSlice, TypeSet::STRING))
                } else if self.frame.snap.string_index_of_fn == Some(target_cell) {
                    Some((RuntimeFn::StringIndexOf, TypeSet::INT32))
                } else if self.frame.snap.string_includes_fn == Some(target_cell) {
                    Some((RuntimeFn::StringIncludes, TypeSet::BOOL))
                } else {
                    None
                };
                if let Some((rt, res_ty)) = str_rt {
                    self.is_pure_read_only = false;
                    let callee = self.reg_val(func);
                    self.emit_guard_fn(callee, target_cell, fs);
                    let after_fs = self
                        .after_call_frame_state(next_pc, dst)
                        .ok_or(BuildFailure::Unsupported)?;
                    let this_val = self.reg_val(this_reg);
                    let arg0 = self.frame.state[start];
                    let arg1 = if argc == 2 {
                        self.frame.state[start + 1]
                    } else {
                        self.c_val(ConstVal::Undefined)
                    };
                    if rt == RuntimeFn::StringStartsWith
                        && argc == 1
                        && let Some(lit) = self.const_str_vals.get(&arg0)
                        && let Some(bytes) = lit.as_str().as_latin1()
                        && (1..=8).contains(&bytes.len())
                    {
                        let mut packed = 0u64;
                        for (i, &b) in bytes.iter().enumerate() {
                            packed |= u64::from(b) << (i * 8);
                        }
                        #[allow(clippy::cast_possible_truncation)]
                        let plen = bytes.len() as u8;
                        let code = self.b.emit_val(
                            Op::Intrinsic(IntrinsicOp::Latin1StartsWithConst(
                                this_val, plen, packed,
                            )),
                            None,
                        );
                        let two = self.c_i32(2);
                        let is_slow = self.b.emit_val(Op::CmpI32(IntCmp::Eq, code, two), None);
                        let (fast_bb, slow_bb, merge_bb) = (
                            self.b.create_block(),
                            self.b.create_block(),
                            self.b.create_block(),
                        );
                        let out_val = self
                            .b
                            .add_block_param(merge_bb, Repr::Tagged, TypeSet::BOOL);
                        self.b.br(is_slow, slow_bb, fast_bb);

                        self.b.switch_to_block(fast_bb);
                        let one = self.c_i32(1);
                        let matched = self.b.emit_val(Op::CmpI32(IntCmp::Eq, code, one), None);
                        let boxed = self.box_bool_inverted(matched, false);
                        self.b.terminate(Terminator::Jump {
                            target: merge_bb,
                            args: vec![boxed],
                        });

                        self.b.switch_to_block(slow_bb);
                        let slow_ret = self.b.emit_val(
                            Op::CallRuntime(rt, vec![this_val, arg0, arg1]),
                            Some(after_fs),
                        );
                        self.b.terminate(Terminator::Jump {
                            target: merge_bb,
                            args: vec![slow_ret],
                        });

                        self.b.switch_to_block(merge_bb);
                        self.set_reg(dst, out_val, TypeSet::BOOL);
                        return Ok(false);
                    }
                    let ret = self.b.emit_val(
                        Op::CallRuntime(rt, vec![this_val, arg0, arg1]),
                        Some(after_fs),
                    );
                    self.set_reg(dst, ret, res_ty);
                    return Ok(false);
                }
            }

            // Fast path 1e: thin zero-copy `Map.prototype.{get,set,has,delete}` and
            // `Set.prototype.{add,has,delete}` helpers (no `CallFrame`, no `StringCell` copy).
            if !self.in_inline_ctor()
                && self.try_emit_collection_method(
                    dst,
                    this_reg,
                    func,
                    target_cell,
                    (start, argc),
                    fs,
                    next_pc,
                )?
            {
                return Ok(false);
            }

            // Fast path 1f: zero-GC `parseFloat(x)` for strings/numbers (deopts on non-string/number).
            if argc == 1
                && self.frame.snap.parse_float_fn == Some(target_cell)
                && !self.in_inline_ctor()
            {
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                let arg0 = self.frame.state[start];
                let ret = self
                    .b
                    .emit_val(Op::CallRuntime(RuntimeFn::ParseFloat, vec![arg0]), Some(fs));
                self.b.emit_void(Op::GuardNotHole(ret), Some(fs));
                self.set_reg(dst, ret, TypeSet::NUMBER);
                return Ok(false);
            }

            // Fast path 1h: zero-GC `Number(x)` for primitives/strings (deopts on objects/symbols/bigints).
            if argc <= 1 && self.frame.snap.number_fn == Some(target_cell) && !self.in_inline_ctor()
            {
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                if argc == 0 {
                    let zero = self.c_val(ConstVal::Raw(RawValue::from_i32(0)));
                    self.set_reg(dst, zero, TypeSet::INT32);
                } else {
                    let arg0 = self.frame.state[start];
                    let ret = self
                        .b
                        .emit_val(Op::CallRuntime(RuntimeFn::ToNumber, vec![arg0]), Some(fs));
                    self.b.emit_void(Op::GuardNotHole(ret), Some(fs));
                    self.set_reg(dst, ret, TypeSet::NUMBER);
                }
                return Ok(false);
            }

            // Fast path 1l: lower `fn.call(thisArg, ...args)` — first trying to inline a
            // monomorphic / same-SFI JS receiver directly, otherwise falling back to `Op::CallJs`
            // on `this_reg` (bypassing `Function.prototype.call`'s native bridge while preserving
            // `TypeError` on non-callable receivers inside `rt_t2_call_generic`).
            if self.frame.snap.function_call_fn == Some(target_cell) && !self.in_inline_ctor() {
                self.is_pure_read_only = false;
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                if let Some((rstate, rtarget)) = self
                    .frame
                    .snap
                    .fn_call_recv_entries
                    .get(usize::from(slot))
                    .and_then(|(st, list)| list.first().copied().map(|t| (*st, t)))
                    && matches!(
                        rstate,
                        call_state::MONOMORPHIC_FN | call_state::MONOMORPHIC_SFI
                    )
                {
                    if argc == 2
                        && rstate == call_state::MONOMORPHIC_FN
                        && self.frame.snap.object_has_own_property_fn == Some(rtarget)
                    {
                        let recv_fn = self.reg_val(this_reg);
                        self.emit_guard_fn(recv_fn, rtarget, fs);
                        let after_fs = self
                            .after_call_frame_state(next_pc, dst)
                            .ok_or(BuildFailure::Unsupported)?;
                        let obj_v = self.frame.state[start];
                        let key_v = self.frame.state[start + 1];
                        let mode_v = self.c_val(ConstVal::Raw(RawValue::from_i32(0)));
                        let ret = self.b.emit_val(
                            Op::CallRuntime(RuntimeFn::HasOwnProperty, vec![obj_v, key_v, mode_v]),
                            Some(after_fs),
                        );
                        self.set_reg(dst, ret, TypeSet::BOOL);
                        return Ok(false);
                    }
                    match self.try_emit_fn_call_inlined(
                        dst,
                        this_reg,
                        (start, argc),
                        (pc, next_pc),
                        fs,
                        rstate,
                        rtarget,
                    )? {
                        InlineOutcome::Continued => return Ok(false),
                        InlineOutcome::Terminated => return Ok(true),
                        InlineOutcome::NotInlined => {}
                    }
                }
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let target_fn = self.reg_val(this_reg);
                let new_this = if argc > 0 {
                    self.frame.state[start]
                } else {
                    self.c_val(ConstVal::Undefined)
                };
                let call_args = if argc > 1 {
                    self.frame.state[start + 1..start + argc].to_vec()
                } else {
                    Vec::new()
                };
                let ret = self.b.emit_val(
                    Op::CallJs(CallTarget::Dynamic(target_fn), new_this, call_args),
                    Some(after_fs),
                );
                self.set_reg(dst, ret, TypeSet::ANY_JS);
                return Ok(false);
            }

            // Fast path 1k: inline `Array.isArray(x)` via `TestObjKind(IsArray)`. When this
            // function has never deoptimized, deopt on exotic `Proxy`/`Host`/`Boxed` (`kind == 2`)
            // so no cold `Op::CallJs` pollutes enclosing loop `writes_any` (unblocking LICM for
            // `Array` dict/fn guards and invariant loads); after any deopt, fall back to a cold
            // `CallJs` branch so revoked Proxies still throw `TypeError` without deopt loops.
            if self.frame.snap.array_is_array_fn == Some(target_cell) && !self.in_inline_ctor() {
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                if argc == 0 {
                    let fval = self.c_val(ConstVal::Raw(RawValue::FALSE));
                    self.set_reg(dst, fval, TypeSet::BOOL);
                    return Ok(false);
                }
                let arg0 = self.frame.state[start];
                let kind = self.b.emit_val(
                    Op::Intrinsic(IntrinsicOp::TestObjKind(arg0, ObjKindTest::IsArray)),
                    None,
                );
                let two = self.c_i32(2);
                if self.frame.snap.deopt_count == 0 {
                    let is_fast = self.b.emit_val(Op::CmpI32(IntCmp::Ne, kind, two), None);
                    self.emit_deopt_if_false(is_fast, fs, boa_mir::DeoptReason::GuardFail);
                    let one = self.c_i32(1);
                    let is_arr = self.b.emit_val(Op::CmpI32(IntCmp::Eq, kind, one), None);
                    let boxed = self.box_bool_inverted(is_arr, false);
                    self.set_reg(dst, boxed, TypeSet::BOOL);
                    return Ok(false);
                }
                self.is_pure_read_only = false;
                let is_slow = self.b.emit_val(Op::CmpI32(IntCmp::Eq, kind, two), None);
                let (fast_bb, slow_bb, merge_bb) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                let out = self
                    .b
                    .add_block_param(merge_bb, Repr::Tagged, TypeSet::BOOL);
                self.b.br(is_slow, slow_bb, fast_bb);

                self.b.switch_to_block(fast_bb);
                let one = self.c_i32(1);
                let is_arr = self.b.emit_val(Op::CmpI32(IntCmp::Eq, kind, one), None);
                let boxed = self.box_bool_inverted(is_arr, false);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![boxed],
                });

                self.b.switch_to_block(slow_bb);
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let this_val = self.reg_val(this_reg);
                let call_args = self.frame.state[start..start + argc].to_vec();
                let slow_ret = self.b.emit_val(
                    Op::CallJs(CallTarget::Dynamic(callee), this_val, call_args),
                    Some(after_fs),
                );
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![slow_ret],
                });

                self.b.switch_to_block(merge_bb);
                self.set_reg(dst, out, TypeSet::BOOL);
                return Ok(false);
            }

            // Fast path 1j: safepoint-backed `Reflect.get(target, key[, receiver])`.
            if (2..=3).contains(&argc)
                && self.frame.snap.reflect_get_fn == Some(target_cell)
                && !self.in_inline_ctor()
            {
                self.is_pure_read_only = false;
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let target_v = self.frame.state[start];
                let key_v = self.frame.state[start + 1];
                let recv_v = if argc == 3 {
                    self.frame.state[start + 2]
                } else {
                    target_v
                };
                let ret = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::ReflectGet, vec![target_v, key_v, recv_v]),
                    Some(after_fs),
                );
                self.set_reg(dst, ret, TypeSet::ANY_JS);
                return Ok(false);
            }

            // Fast path 1j-2: `Object.prototype.hasOwnProperty(key)` and `Object.hasOwn(obj, key)`.
            if !self.in_inline_ctor()
                && ((argc == 1 && self.frame.snap.object_has_own_property_fn == Some(target_cell))
                    || (argc == 2 && self.frame.snap.object_has_own_fn == Some(target_cell)))
            {
                self.is_pure_read_only = false;
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let (obj_v, key_v, obj_first) = if argc == 1 {
                    (self.reg_val(this_reg), self.frame.state[start], 0)
                } else {
                    (self.frame.state[start], self.frame.state[start + 1], 1)
                };
                let mode_v = self.c_val(ConstVal::Raw(RawValue::from_i32(obj_first)));
                let ret = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::HasOwnProperty, vec![obj_v, key_v, mode_v]),
                    Some(after_fs),
                );
                self.set_reg(dst, ret, TypeSet::BOOL);
                return Ok(false);
            }

            // Fast path 1i: inline global `isNaN(x)` for numeric operands (`x !== x`).
            if argc == 1 && self.frame.snap.is_nan_fn == Some(target_cell) && !self.in_inline_ctor()
            {
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                if self.frame.state_ty[start] == TypeSet::INT32 {
                    let fval = self.c_val(ConstVal::Raw(RawValue::FALSE));
                    self.set_reg(dst, fval, TypeSet::BOOL);
                } else {
                    let arg0 = self.frame.state[start];
                    let f = self.guard_unbox_f64_val(arg0, fs);
                    let is_nan = self.b.emit_val(Op::CmpF64(FloatCmp::Ne, f, f), None);
                    let boxed = self.box_bool_inverted(is_nan, false);
                    self.set_reg(dst, boxed, TypeSet::BOOL);
                }
                return Ok(false);
            }

            // Fast path 1g: inline `String.prototype.charCodeAt(i)` for in-bounds Latin-1 code units.
            if argc == 1
                && self.frame.snap.string_char_code_at_fn == Some(target_cell)
                && !self.in_inline_ctor()
            {
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                let str_val = self.reg_val(this_reg);
                self.b.emit_void(Op::GuardString(str_val), Some(fs));
                let idx_val = self.frame.state[start];
                let idx = self.guard_unbox_i32_val(idx_val, fs);
                let len = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::StringLength(str_val)), None);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let ch = self.b.emit_val(
                    Op::Intrinsic(IntrinsicOp::StringChar(str_val, idx)),
                    Some(fs),
                );
                let byte = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::Latin1CharByte(ch)), None);
                self.box_set_i32(dst, byte);
                return Ok(false);
            }

            // Fast path 2: pure direct native self-recursion (`fib`, including CJS/ESM closure-scoped).
            if self.frame.pure_for_self_call
                && !self.uses_this
                && argc <= 8
                && self.frame.snap.self_fn == Some(target_cell)
            {
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                let needed = if self.frame.env_stack_idx.is_some() {
                    usize::from(ENV_PARAM_IDX) + 1
                } else {
                    argc.max(self.frame.max_arg_count as usize)
                };
                let mut call_args = Vec::with_capacity(needed);
                for i in 0..argc {
                    call_args.push(self.frame.state[start + i]);
                }
                if needed > argc {
                    let undef = self.c_val(ConstVal::Undefined);
                    call_args.resize(needed, undef);
                }
                if self.frame.env_stack_idx.is_some() {
                    call_args[usize::from(ENV_PARAM_IDX)] = self.frame.env_param;
                }
                let ret = self.b.emit_val(Op::CallSelf(call_args), Some(fs));
                self.set_reg(dst, ret, TypeSet::ANY_JS);
                return Ok(false);
            }

            // Fast path 3: monomorphic small ordinary JS callee inlining.
            match self.try_emit_inlined_call(
                dst,
                this_reg,
                func,
                target_cell,
                (start, argc),
                (pc, next_pc),
                fs,
            )? {
                InlineOutcome::Continued => return Ok(false),
                InlineOutcome::Terminated => return Ok(true),
                InlineOutcome::NotInlined => {}
            }
        }

        // Fast path 3b: multi-closure same-SFI (`MONOMORPHIC_SFI`) ordinary JS callee inlining.
        if cstate == call_state::MONOMORPHIC_SFI
            && let Some(example_fn) = ctarget
        {
            match self.try_emit_sfi_inlined_call(
                dst,
                this_reg,
                func,
                example_fn,
                (start, argc),
                (pc, next_pc),
                fs,
            )? {
                InlineOutcome::Continued => return Ok(false),
                InlineOutcome::Terminated => return Ok(true),
                InlineOutcome::NotInlined => {}
            }
        }

        // Fast path 4: 1–4 target polymorphic devirtualized inlining from `ProtoLoad` / `super` ICs
        // (preferred over call-slot `POLYMORPHIC` because it reflects current prototype resolution).
        if let Some(candidates) = self.frame.reg_known_fns[usize::from(func)].clone() {
            match self.try_emit_poly_inlined_call(
                dst,
                this_reg,
                func,
                &candidates,
                (start, argc),
                (pc, next_pc),
                fs,
            )? {
                InlineOutcome::Continued => return Ok(false),
                InlineOutcome::Terminated => return Ok(true),
                InlineOutcome::NotInlined => {}
            }
        }

        // Fast path 4b: 2–3 target polymorphic SFI (`call_state::POLYMORPHIC`) JS callee inlining.
        if cstate == call_state::POLYMORPHIC
            && let Some(poly_targets) = self
                .frame
                .snap
                .poly_call_entries
                .get(usize::from(slot))
                .cloned()
            && !poly_targets.is_empty()
        {
            match self.try_emit_poly_sfi_inlined_call(
                dst,
                this_reg,
                func,
                &poly_targets,
                (start, argc),
                (pc, next_pc),
                fs,
            )? {
                InlineOutcome::Continued => return Ok(false),
                InlineOutcome::Terminated => return Ok(true),
                InlineOutcome::NotInlined => {}
            }
        }

        // General path: safepoint-backed `CallJs` -> `rt_t2_call_generic` (with T2-to-T2 fast path).
        if self.in_inline_ctor() {
            return Err(BuildFailure::Unsupported);
        }
        self.is_pure_read_only = false;
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let mut call_args = Vec::with_capacity(argc);
        for i in 0..argc {
            call_args.push(self.frame.state[start + i]);
        }
        let ret = self.b.emit_val(
            Op::CallJs(CallTarget::Dynamic(callee_val), this_val, call_args),
            Some(after_fs),
        );
        self.set_reg(dst, ret, TypeSet::ANY_JS);
        Ok(false)
    }

    pub(super) fn emit_store_empty_object(
        &mut self,
        dst: RegisterOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let (shape, words) = self
            .frame
            .snap
            .empty_obj_shape
            .ok_or(BuildFailure::Unsupported)?;
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(shape);
        let obj = self.b.emit_val(Op::Allocate(sref, words), Some(fs));
        self.fresh_nursery_objs.insert(obj);
        self.set_reg(dst, obj, TypeSet::OBJECT);
        Ok(())
    }

    pub(super) fn emit_store_object_literal(
        &mut self,
        dst: RegisterOperand,
        index: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        let Some((shape, words)) = self
            .frame
            .snap
            .object_literal_shapes
            .get(usize::from(index))
            .copied()
            .flatten()
        else {
            return self.emit_cold_unreached_or_needs_fb(pc);
        };
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(shape);
        let obj = self.b.emit_val(Op::Allocate(sref, words), Some(fs));
        self.fresh_nursery_objs.insert(obj);
        self.set_reg(dst, obj, TypeSet::OBJECT);
        Ok(false)
    }

    fn emit_string_const_val(&mut self, index: IndexOperand) -> Result<ValueId, BuildFailure> {
        let idx = usize::from(index);
        if let Some(perm_raw) = self
            .frame
            .snap
            .string_literal_raws
            .get(idx)
            .copied()
            .flatten()
        {
            let v = self.c_val(ConstVal::Raw(perm_raw));
            self.perm_str_vals.insert(v);
            if let Some(b) = self
                .frame
                .snap
                .string_literal_bytes
                .get(idx)
                .copied()
                .flatten()
            {
                self.latin1_char_vals.insert(v, Some(b));
            }
            if let Some(Some(s)) = self.frame.snap.string_literals.get(idx) {
                self.const_str_vals.insert(v, s.clone());
            }
            return Ok(v);
        }
        let Some(s) = self
            .frame
            .snap
            .string_literals
            .get(idx)
            .and_then(|o| o.as_ref())
            .cloned()
        else {
            return Err(BuildFailure::Unsupported);
        };
        let tv = TracedValue::from_js_value(s.clone().into());
        let raw = tv.raw();
        drop(tv);
        self.string_consts.push(s.clone());
        let v = self.c_val(ConstVal::Raw(raw));
        self.const_str_vals.insert(v, s);
        Ok(v)
    }

    pub(super) fn emit_store_literal(
        &mut self,
        dst: RegisterOperand,
        index: IndexOperand,
    ) -> Result<(), BuildFailure> {
        let v = self.emit_string_const_val(index)?;
        self.set_reg(dst, v, TypeSet::STRING);
        Ok(())
    }

    pub(super) fn emit_store_regexp(
        &mut self,
        dst: RegisterOperand,
        pattern_index: IndexOperand,
        flags_index: IndexOperand,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let pat = self.emit_string_const_val(pattern_index)?;
        let flg = self.emit_string_const_val(flags_index)?;
        let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(2)));
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let re = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![pat, flg, mode]),
            Some(after_fs),
        );
        self.set_reg(dst, re, TypeSet::OBJECT);
        Ok(())
    }

    pub(super) fn emit_store_new_array(
        &mut self,
        dst: RegisterOperand,
        pc: u32,
        block_tail: &[DecodedInst],
    ) -> Result<(), BuildFailure> {
        let shape = self
            .frame
            .snap
            .empty_array_shape
            .ok_or(BuildFailure::Unsupported)?;
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(shape);
        let arr = self.b.emit_val(Op::Allocate(sref, 5), Some(fs));
        let zero = self.c_i32(0);
        let _ = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::InitArrayHeader(arr, zero)), None);
        // Pre-estimate initial backing capacity from consecutive intra-block `PushValueToArray`
        // instructions initializing this array literal (`[a, b, c, d, e, ...]`), avoiding mid-literal
        // slow-path reallocations while capping inline TLAB zero-init at 32 slots.
        let mut literal_pushes = 0u16;
        let mut has_method_call = false;
        let dst_bit = super::graph::reg_bit(dst, self.frame.reg_count);
        for next in block_tail {
            match next.instr {
                Instruction::PushValueToArray { array, .. }
                    if u32::from(array) == u32::from(dst) =>
                {
                    literal_pushes = literal_pushes.saturating_add(1);
                }
                Instruction::CallReg { this, .. } if u32::from(this) == u32::from(dst) => {
                    has_method_call = true;
                }
                _ => {
                    let (_, writes) =
                        super::graph::instr_reg_rw(&next.instr, self.frame.reg_count, 0);
                    if (writes & dst_bit) != 0 {
                        break;
                    }
                }
            }
        }
        if literal_pushes > 4 {
            let cap = literal_pushes.next_power_of_two().min(32);
            self.array_init_cap.insert(arr, cap);
        } else if literal_pushes == 0 && has_method_call {
            self.array_init_cap.insert(arr, 8);
        }
        self.set_reg(dst, arr, TypeSet::OBJECT);
        Ok(())
    }

    pub(super) fn emit_store_array_literal(
        &mut self,
        dst: RegisterOperand,
        index: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        let Some((shape, tpl_elems, len)) = self
            .frame
            .snap
            .array_literals
            .get(usize::from(index))
            .copied()
            .flatten()
        else {
            return self.emit_cold_unreached_or_needs_fb(pc);
        };
        let len_i32 = i32::try_from(len).map_err(|_| BuildFailure::Unsupported)?;
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(shape);
        let tref = self.consts.intern(tpl_elems);
        let arr = self.b.emit_val(Op::Allocate(sref, 5), Some(fs));
        let len_v = self.c_i32(len_i32);
        let _ = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::InitArrayHeader(arr, len_v)),
            None,
        );
        let tpl_val = self.c_val(ConstVal::Heap(tref));
        self.b.emit_void(
            Op::StoreField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                tpl_val,
                true,
            ),
            None,
        );
        self.set_reg(dst, arr, TypeSet::OBJECT);
        Ok(false)
    }

    /// Picks the target dense array shape for transitioning an empty array on its first element.
    fn target_packed_array_shape(&self, val_ty: TypeSet) -> Option<CellPtr> {
        if val_ty == TypeSet::INT32 {
            self.frame.snap.packed_array_shapes[0]
        } else if val_ty == TypeSet::DOUBLE {
            self.frame.snap.packed_array_shapes[1]
        } else {
            self.frame.snap.packed_array_shapes[2]
        }
    }

    /// Emits an inline TLAB `ElementsCell` allocation (`cap = init_cap`) + first element store for an
    /// empty array (`len == 0 && elements == NULL`). When `target_shape` is `Some`, checks
    /// `TestShape(arr, expected_shape)` and updates `arr`'s header shape to `target_shape`; when
    /// `None`, checks `TestShape(arr, expected_shape)` without mutating the header shape.
    #[allow(clippy::too_many_arguments)]
    fn emit_empty_array_tlab_push(
        &mut self,
        arr: ValueId,
        val: ValueId,
        val_wb: bool,
        expected_shape: CellPtr,
        target_shape: Option<CellPtr>,
        init_cap: u16,
        fs: boa_mir::FsId,
        slow_bb: boa_mir::BlockId,
        done_bb: boa_mir::BlockId,
        done_arg: Option<ValueId>,
    ) {
        let exp_ref = self.consts.intern(expected_shape);
        let is_shape = self.b.emit_val(Op::TestShape(arr, exp_ref), None);
        let chk_len = self.b.create_block();
        self.b.br(is_shape, chk_len, slow_bb);

        self.b.switch_to_block(chk_len);
        let len = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let zero = self.c_i32(0);
        let is_zero = self.b.emit_val(Op::CmpI32(IntCmp::Eq, len, zero), None);
        let chk_elems = self.b.create_block();
        self.b.br(is_zero, chk_elems, slow_bb);

        self.b.switch_to_block(chk_elems);
        let cur_elems = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        let null_v = self.c_val(ConstVal::Null);
        let is_null = self
            .b
            .emit_val(Op::CmpTaggedIdentity(cur_elems, null_v), None);
        let chk_flags = self.b.create_block();
        self.b.br(is_null, chk_flags, slow_bb);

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
        let chk_rc = self.b.create_block();
        self.b.br(aflags_ok, chk_rc, slow_bb);

        self.b.switch_to_block(chk_rc);
        let not_rc = self.b.emit_val(Op::TestNotRc(val), None);
        let alloc_bb = self.b.create_block();
        self.b.br(not_rc, alloc_bb, slow_bb);

        self.b.switch_to_block(alloc_bb);
        let sw = self.c_val(ConstVal::Word(elements_shape_word()));
        let new_elems = self
            .b
            .emit_val(Op::AllocElements(sw, init_cap.clamp(4, 32)), Some(fs));
        let _ = val_wb;
        // Store `val` into fresh young `new_elems[0]` BEFORE attaching `new_elems` / updating
        // `arr`'s shape & length; fresh nursery `ElementsCell` needs no write barrier.
        self.b
            .emit_void(Op::StoreElement(new_elems, zero, val, false), None);
        if let Some(new_shape) = target_shape {
            let tref = self.consts.intern(new_shape);
            self.b.emit_void(Op::StoreHeaderShape(arr, tref), None);
        }
        self.b.emit_void(
            Op::StoreField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                new_elems,
                true,
            ),
            None,
        );
        let _ = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, one)), None);
        self.b.terminate(Terminator::Jump {
            target: done_bb,
            args: done_arg.into_iter().collect(),
        });
    }

    pub(super) fn emit_push_value_to_array(
        &mut self,
        value: RegisterOperand,
        array: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        if self.in_inline_ctor() {
            return Err(BuildFailure::Unsupported);
        }
        self.is_pure_read_only = false;
        let pre_fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
        let arr = self.reg_val(array);
        let val = self.reg_val(value);
        let val_ty = self.frame.state_ty[usize::from(value)];
        let val_wb = val_ty.contains(TypeSet::OBJECT);
        let proto_ref = self.consts.intern(self.frame.snap.array_proto);

        let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());

        // Fast path A: already-dense array with backing store & spare capacity (`[a, b, c]`).
        let is_arr = self.b.emit_val(Op::TestDenseArray(arr, proto_ref), None);
        let chk_elems = self.b.create_block();
        let try_empty = self.b.create_block();
        self.b.br(is_arr, chk_elems, try_empty);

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
        let chk_store = self.b.create_block();
        self.b.br(is_null, slow_bb, chk_store);

        self.b.switch_to_block(chk_store);
        let store_ok = self.b.emit_val(Op::TestDenseStore(arr, elems, val), None);
        let chk_cap = self.b.create_block();
        self.b.br(store_ok, chk_cap, slow_bb);

        self.b.switch_to_block(chk_cap);
        let len = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let cap = self.b.emit_val(
            Op::LoadField(
                elems,
                FieldKind::Fixed,
                u32_off(ELEMENTS_CAPACITY_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let in_cap = self.b.emit_val(Op::CmpI32(IntCmp::Ult, len, cap), None);
        let fast_bb = self.b.create_block();
        self.b.br(in_cap, fast_bb, slow_bb);

        self.b.switch_to_block(fast_bb);
        self.b
            .emit_void(Op::StoreElement(elems, len, val, val_wb), None);
        let one = self.c_i32(1);
        let new_len = self
            .b
            .emit_val(Op::AddI32(len, one, OnOverflow::Wrap), None);
        let _ = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, new_len)),
            None,
        );
        self.b.jmp(merge_bb);

        // Fast path B: fresh empty array (`[]` -> `[v]`) allocated inline in TLAB.
        self.b.switch_to_block(try_empty);
        if let (Some(empty_shape), Some(target_shape)) = (
            self.frame.snap.empty_array_shape,
            self.target_packed_array_shape(val_ty),
        ) {
            let init_cap = self.array_init_cap.get(&arr).copied().unwrap_or(4);
            self.emit_empty_array_tlab_push(
                arr,
                val,
                val_wb,
                empty_shape,
                Some(target_shape),
                init_cap,
                pre_fs,
                slow_bb,
                merge_bb,
                None,
            );
        } else {
            self.b.jmp(slow_bb);
        }

        self.b.switch_to_block(slow_bb);
        let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(1)));
        let _ = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![arr, val, mode]),
            Some(post_fs),
        );
        self.b.jmp(merge_bb);

        self.b.switch_to_block(merge_bb);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inline_array_push(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        arg_idx: usize,
        target_cell: CellPtr,
        fs: boa_mir::FsId,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let callee = self.reg_val(func);
        self.emit_guard_fn(callee, target_cell, fs);
        self.b.emit_void(
            Op::GuardProtector(ProtectorId::new(ProtectorKind::NoElements as u16)),
            Some(fs),
        );
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let arr = self.reg_val(this_reg);
        let val = self.frame.state[arg_idx];
        let val_ty = self.frame.state_ty[arg_idx];
        let val_wb = !self.perm_str_vals.contains(&val)
            && val_ty.intersects(TypeSet::OBJECT | TypeSet::STRING);
        let proto_ref = self.consts.intern(self.frame.snap.array_proto);

        let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());
        let res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);

        // Compact single in-capacity fast path per `arr.push(v)` site: keeps large parsers within
        // 32 KiB L1i and fast Cranelift compile times while retaining inline TLAB empty-array
        // initialization for compact functions (`outer_bytecode_len <= 1200`) and delegating
        // `ElementsKind` widening, 2x growth, and large-function empty-array init to zero-safepoint
        // `try_tlab_dense_array_push_grow` inside `rt_t2_array_push_slow(mode = 0)`.
        let inline_empty_bb = if (self.outer_bytecode_len <= 1200 || val_ty == TypeSet::OBJECT)
            && self.frame.snap.empty_array_shape.is_some()
            && self.target_packed_array_shape(val_ty).is_some()
        {
            Some(self.b.create_block())
        } else {
            None
        };
        let shape_miss_bb = inline_empty_bb.unwrap_or(slow_bb);

        let use_packed_any_lane = self.frame.snap.packed_array_shapes[2].is_some()
            && val_ty != TypeSet::INT32
            && val_ty != TypeSet::DOUBLE;
        if use_packed_any_lane && let Some(packed_any) = self.frame.snap.packed_array_shapes[2] {
            let pa_ref = self.consts.intern(packed_any);
            let is_pa = self.b.emit_val(Op::TestShape(arr, pa_ref), None);
            let pa_bb = self.b.create_block();
            self.b.br(is_pa, pa_bb, shape_miss_bb);

            self.b.switch_to_block(pa_bb);
            let val_may_be_rc = !self.perm_str_vals.contains(&val)
                && val_ty.intersects(TypeSet::STRING | TypeSet::SYMBOL | TypeSet::BIGINT);
            if val_may_be_rc {
                let not_rc = self.b.emit_val(Op::TestNotRc(val), None);
                let pa_non_rc_bb = self.b.create_block();
                self.b.br(not_rc, pa_non_rc_bb, slow_bb);
                self.b.switch_to_block(pa_non_rc_bb);
            }
            let pa_elems = self.b.emit_val(
                Op::LoadField(
                    arr,
                    FieldKind::Fixed,
                    u32_off(OBJECT_ELEMENTS_OFFSET),
                    Repr::Tagged,
                ),
                None,
            );
            let null_v = self.c_val(ConstVal::Null);
            let pa_null = self
                .b
                .emit_val(Op::CmpTaggedIdentity(pa_elems, null_v), None);
            let pa_flags_bb = self.b.create_block();
            self.b.br(pa_null, slow_bb, pa_flags_bb);

            self.b.switch_to_block(pa_flags_bb);
            let oflags = self.b.emit_val(
                Op::LoadField(
                    arr,
                    FieldKind::Fixed,
                    u32_off(OBJECT_FLAGS_OFFSET),
                    Repr::Int32,
                ),
                None,
            );
            let eflags = self.b.emit_val(
                Op::LoadField(
                    pa_elems,
                    FieldKind::Fixed,
                    u32_off(boa_jit_abi::ELEMENTS_FLAGS_OFFSET),
                    Repr::Int32,
                ),
                None,
            );
            let aflags = self.b.emit_val(
                Op::LoadField(
                    arr,
                    FieldKind::Fixed,
                    u32_off(ARRAY_FLAGS_OFFSET),
                    Repr::Int32,
                ),
                None,
            );
            let forb = self.c_i32(
                (ObjectFlags::NOT_EXTENSIBLE.bits()
                    | ObjectFlags::IS_PROTOTYPE.bits()
                    | ObjectFlags::WATCHED.bits()) as i32,
            );
            let one = self.c_i32(1);
            let zero = self.c_i32(0);
            let bad_o = self
                .b
                .emit_val(Op::BitOpI32(BitOp::And, oflags, forb), None);
            let bad_e = self.b.emit_val(Op::BitOpI32(BitOp::And, eflags, one), None);
            let bad_oe = self.b.emit_val(Op::BitOpI32(BitOp::Or, bad_o, bad_e), None);
            let not_w = self.b.emit_val(Op::BitOpI32(BitOp::Xor, aflags, one), None);
            let bad_w = self.b.emit_val(Op::BitOpI32(BitOp::And, not_w, one), None);
            let bad_all = self
                .b
                .emit_val(Op::BitOpI32(BitOp::Or, bad_oe, bad_w), None);
            let flags_ok = self.b.emit_val(Op::CmpI32(IntCmp::Eq, bad_all, zero), None);
            let pa_cap_bb = self.b.create_block();
            self.b.br(flags_ok, pa_cap_bb, slow_bb);

            self.b.switch_to_block(pa_cap_bb);
            let pa_len = self
                .b
                .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
            let pa_cap = self.b.emit_val(
                Op::LoadField(
                    pa_elems,
                    FieldKind::Fixed,
                    u32_off(ELEMENTS_CAPACITY_OFFSET),
                    Repr::Int32,
                ),
                None,
            );
            let pa_in_cap = self
                .b
                .emit_val(Op::CmpI32(IntCmp::Ult, pa_len, pa_cap), None);
            let pa_store_bb = self.b.create_block();
            self.b.br(pa_in_cap, pa_store_bb, slow_bb);

            self.b.switch_to_block(pa_store_bb);
            self.b
                .emit_void(Op::StoreElement(pa_elems, pa_len, val, val_wb), None);
            let pa_new_len = self
                .b
                .emit_val(Op::AddI32(pa_len, one, OnOverflow::Wrap), None);
            let _ = self.b.emit_val(
                Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, pa_new_len)),
                None,
            );
            let pa_boxed = self.b.emit_val(Op::BoxInt32(pa_new_len), None);
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![pa_boxed],
            });
        } else {
            let is_arr = self.b.emit_val(Op::TestDenseArray(arr, proto_ref), None);
            let chk_elems = self.b.create_block();
            self.b.br(is_arr, chk_elems, shape_miss_bb);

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
            let chk_store = self.b.create_block();
            self.b.br(is_null, slow_bb, chk_store);

            self.b.switch_to_block(chk_store);
            let store_ok = self.b.emit_val(Op::TestDenseStore(arr, elems, val), None);
            let chk_cap = self.b.create_block();
            self.b.br(store_ok, chk_cap, slow_bb);

            self.b.switch_to_block(chk_cap);
            let len = self
                .b
                .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
            let cap = self.b.emit_val(
                Op::LoadField(
                    elems,
                    FieldKind::Fixed,
                    u32_off(ELEMENTS_CAPACITY_OFFSET),
                    Repr::Int32,
                ),
                None,
            );
            let in_cap = self.b.emit_val(Op::CmpI32(IntCmp::Ult, len, cap), None);
            let fast_bb = self.b.create_block();
            self.b.br(in_cap, fast_bb, slow_bb);

            self.b.switch_to_block(fast_bb);
            self.b
                .emit_void(Op::StoreElement(elems, len, val, val_wb), None);
            let one = self.c_i32(1);
            let new_len = self
                .b
                .emit_val(Op::AddI32(len, one, OnOverflow::Wrap), None);
            let _ = self.b.emit_val(
                Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, new_len)),
                None,
            );
            let boxed = self.b.emit_val(Op::BoxInt32(new_len), None);
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![boxed],
            });
        }

        if let Some(try_empty) = inline_empty_bb
            && let (Some(empty_shape), Some(target_shape)) = (
                self.frame.snap.empty_array_shape,
                self.target_packed_array_shape(val_ty),
            )
        {
            self.b.switch_to_block(try_empty);
            let boxed_one = self.c_val(ConstVal::Raw(RawValue::from_i32(1)));
            let init_cap = self
                .array_init_cap
                .get(&arr)
                .copied()
                .unwrap_or(if self.caller_has_loop { 8 } else { 4 });
            self.emit_empty_array_tlab_push(
                arr,
                val,
                val_wb,
                empty_shape,
                Some(target_shape),
                init_cap,
                fs,
                slow_bb,
                merge_bb,
                Some(boxed_one),
            );
        }

        self.b.switch_to_block(slow_bb);
        let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(0)));
        let slow_res = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![arr, val, mode]),
            Some(after_fs),
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![slow_res],
        });

        self.b.switch_to_block(merge_bb);
        self.set_reg(dst, res, TypeSet::ANY_JS);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inline_array_pop(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        fs: boa_mir::FsId,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let callee = self.reg_val(func);
        let fref = self.emit_guard_fn(callee, target_cell, fs);
        self.b.emit_void(
            Op::GuardProtector(ProtectorId::new(ProtectorKind::NoElements as u16)),
            Some(fs),
        );
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let arr = self.reg_val(this_reg);
        let proto_ref = self.consts.intern(self.frame.snap.array_proto);

        let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());
        let res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);

        let is_arr = self.b.emit_val(Op::TestDenseArray(arr, proto_ref), None);
        let chk_elems = self.b.create_block();
        self.b.br(is_arr, chk_elems, slow_bb);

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
        let chk_store = self.b.create_block();
        self.b.br(is_null, slow_bb, chk_store);

        self.b.switch_to_block(chk_store);
        // An `Int32` dummy value checks `!NOT_EXTENSIBLE | !IS_PROTOTYPE | !WATCHED`, writable
        // `length`, and `!COW` uniformly across all 6 dense `ElementsKind`s.
        let dummy_i32 = self.c_val(ConstVal::Raw(RawValue::from_i32(0)));
        let store_ok = self
            .b
            .emit_val(Op::TestDenseStore(arr, elems, dummy_i32), None);
        let chk_len = self.b.create_block();
        self.b.br(store_ok, chk_len, slow_bb);

        self.b.switch_to_block(chk_len);
        let len = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let zero = self.c_i32(0);
        let gt0 = self.b.emit_val(Op::CmpI32(IntCmp::Gt, len, zero), None);
        let chk_cap = self.b.create_block();
        self.b.br(gt0, chk_cap, slow_bb);

        self.b.switch_to_block(chk_cap);
        let cap = self.b.emit_val(
            Op::LoadField(
                elems,
                FieldKind::Fixed,
                u32_off(ELEMENTS_CAPACITY_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let le_cap = self.b.emit_val(Op::CmpI32(IntCmp::Le, len, cap), None);
        let load_bb = self.b.create_block();
        self.b.br(le_cap, load_bb, slow_bb);

        self.b.switch_to_block(load_bb);
        let one = self.c_i32(1);
        let new_len = self
            .b
            .emit_val(Op::SubI32(len, one, OnOverflow::Wrap), None);
        let val = self.b.emit_val(Op::LoadElement(elems, new_len), None);
        let hole = self.c_val(ConstVal::Hole);
        let is_hole = self.b.emit_val(Op::CmpTaggedIdentity(val, hole), None);
        let chk_rc = self.b.create_block();
        self.b.br(is_hole, slow_bb, chk_rc);

        self.b.switch_to_block(chk_rc);
        let not_rc = self.b.emit_val(Op::TestNotRc(val), None);
        let fast_bb = self.b.create_block();
        self.b.br(not_rc, fast_bb, slow_bb);

        self.b.switch_to_block(fast_bb);
        self.b
            .emit_void(Op::StoreElement(elems, new_len, hole, false), None);
        let _ = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, new_len)),
            None,
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![val],
        });

        self.b.switch_to_block(slow_bb);
        let slow_res = self.b.emit_val(
            Op::CallJs(CallTarget::Known(fref), arr, Vec::new()),
            Some(after_fs),
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![slow_res],
        });

        self.b.switch_to_block(merge_bb);
        self.set_reg(dst, res, TypeSet::ANY_JS);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_construct_reg(
        &mut self,
        dst: RegisterOperand,
        func: RegisterOperand,
        args_start: RegisterOperand,
        argument_count: IndexOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        let (cstate, ctarget) = self
            .frame
            .snap
            .call_entries
            .get(usize::from(slot))
            .copied()
            .unwrap_or((call_state::UNINITIALIZED, None));
        if cstate == call_state::UNINITIALIZED {
            if self.can_soft_deopt_cold() {
                return self.emit_cold_unreached_or_needs_fb(pc);
            }
            if !((self.frame.snap.invocation_count >= 32 || self.frame.snap.profiler_ticks >= 512)
                && !self.in_osr_tail
                && !self.in_inline_ctor())
            {
                return Err(BuildFailure::NeedsFeedback);
            }
            // Mature hot function whose entry/header call site never populated call feedback:
            // fall through to safepoint `CallJs` instead of stalling in `NeedsFeedback` forever.
        }
        let argc = usize::from(argument_count);
        let start = usize::from(args_start);
        if start + argc > self.frame.reg_count {
            return Err(BuildFailure::Unsupported);
        }
        if cstate == call_state::MONOMORPHIC_FN
            && let Some(target_cell) = ctarget
        {
            if argc == 0 && self.frame.snap.map_ctor_fn == Some(target_cell) {
                if let Some(map_shape) = self.frame.snap.map_default_shape {
                    let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                    self.is_pure_read_only = false;
                    let callee = self.reg_val(func);
                    self.emit_guard_fn(callee, target_cell, fs);
                    let sref = self.consts.intern(map_shape);
                    let map_obj = self.b.emit_val(Op::Allocate(sref, 5), Some(fs));
                    self.set_reg(dst, map_obj, TypeSet::OBJECT);
                    return Ok(false);
                }
                if !self.in_inline_ctor() {
                    let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                    let after_fs = self
                        .after_call_frame_state(next_pc, dst)
                        .ok_or(BuildFailure::Unsupported)?;
                    self.is_pure_read_only = false;
                    let callee = self.reg_val(func);
                    self.emit_guard_fn(callee, target_cell, fs);
                    let ret = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::NewMap, Vec::new()),
                        Some(after_fs),
                    );
                    self.set_reg(dst, ret, TypeSet::OBJECT);
                    return Ok(false);
                }
            }
            if argc == 0
                && !self.in_inline_ctor()
                && self.frame.snap.set_ctor_fn == Some(target_cell)
            {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                self.is_pure_read_only = false;
                let callee = self.reg_val(func);
                self.emit_guard_fn(callee, target_cell, fs);
                let ret = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::NewSet, Vec::new()),
                    Some(after_fs),
                );
                self.set_reg(dst, ret, TypeSet::OBJECT);
                return Ok(false);
            }
            if matches!(
                self.frame.snap.inline_ctors.get(&target_cell.addr()),
                Some(CtorSnap::WarmingUp)
            ) {
                if !self.frame.warm_for_cold_deopt {
                    return Err(BuildFailure::NeedsFeedback);
                }
            } else {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                self.is_pure_read_only = false;
                match self.try_emit_inlined_construct(
                    dst,
                    func,
                    target_cell,
                    (start, argc),
                    (pc, next_pc),
                    fs,
                )? {
                    InlineOutcome::Continued => return Ok(false),
                    InlineOutcome::Terminated => return Ok(true),
                    InlineOutcome::NotInlined => {}
                }
            }
        }
        if self.in_inline_ctor() {
            return Err(BuildFailure::Unsupported);
        }
        // General fallback: safepoint-backed `RuntimeFn::ConstructGeneric`.
        self.is_pure_read_only = false;
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let mut rt_args = Vec::with_capacity(argc + 1);
        rt_args.push(self.reg_val(func));
        for i in 0..argc {
            rt_args.push(self.frame.state[start + i]);
        }
        let ret = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::ConstructGeneric, rt_args),
            Some(after_fs),
        );
        self.set_reg(dst, ret, TypeSet::OBJECT);
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_collection_method(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        fs: boa_mir::FsId,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        let (rt_fn, needs_two_args, res_ty) = if self.frame.snap.map_get_fn == Some(target_cell) {
            (RuntimeFn::MapGet, false, TypeSet::ANY_JS)
        } else if self.frame.snap.map_set_fn == Some(target_cell) {
            (RuntimeFn::MapSet, true, TypeSet::OBJECT)
        } else if self.frame.snap.map_has_fn == Some(target_cell) {
            (RuntimeFn::MapHas, false, TypeSet::BOOL)
        } else if self.frame.snap.map_delete_fn == Some(target_cell) {
            (RuntimeFn::MapDelete, false, TypeSet::BOOL)
        } else if self.frame.snap.set_add_fn == Some(target_cell) {
            (RuntimeFn::SetAdd, false, TypeSet::OBJECT)
        } else if self.frame.snap.set_has_fn == Some(target_cell) {
            (RuntimeFn::SetHas, false, TypeSet::BOOL)
        } else if self.frame.snap.set_delete_fn == Some(target_cell) {
            (RuntimeFn::SetDelete, false, TypeSet::BOOL)
        } else if self.frame.snap.weak_map_get_fn == Some(target_cell) {
            (RuntimeFn::WeakMapGet, false, TypeSet::ANY_JS)
        } else if self.frame.snap.weak_map_set_fn == Some(target_cell) {
            (RuntimeFn::WeakMapSet, true, TypeSet::OBJECT)
        } else if self.frame.snap.weak_map_has_fn == Some(target_cell) {
            (RuntimeFn::WeakMapHas, false, TypeSet::BOOL)
        } else if self.frame.snap.weak_map_delete_fn == Some(target_cell) {
            (RuntimeFn::WeakMapDelete, false, TypeSet::BOOL)
        } else {
            return Ok(false);
        };
        let (start, argc) = arg_span;
        self.is_pure_read_only = false;
        let callee = self.reg_val(func);
        self.emit_guard_fn(callee, target_cell, fs);
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let recv = self.reg_val(this_reg);
        let first_val = if argc >= 1 {
            self.frame.state[start]
        } else {
            self.c_val(ConstVal::Undefined)
        };
        let rt_args = if needs_two_args {
            let second_val = if argc >= 2 {
                self.frame.state[start + 1]
            } else {
                self.c_val(ConstVal::Undefined)
            };
            vec![recv, first_val, second_val]
        } else {
            vec![recv, first_val]
        };
        let ret = self
            .b
            .emit_val(Op::CallRuntime(rt_fn, rt_args), Some(after_fs));
        self.set_reg(dst, ret, res_ty);
        Ok(true)
    }

    fn emit_math_intrinsic(
        &mut self,
        op: MathIntrinsic,
        dst: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        fs: boa_mir::FsId,
    ) -> Result<(), BuildFailure> {
        let (args_start, argc) = arg_span;
        let callee = self.reg_val(func);
        self.emit_guard_fn(callee, target_cell, fs);
        match op {
            MathIntrinsic::Abs
            | MathIntrinsic::Sqrt
            | MathIntrinsic::Floor
            | MathIntrinsic::Ceil
            | MathIntrinsic::Trunc => {
                if argc < 1 {
                    return Err(BuildFailure::Unsupported);
                }
                let a = self.guard_unbox_f64_val(self.frame.state[args_start], fs);
                let iop = match op {
                    MathIntrinsic::Abs => IntrinsicOp::MathAbsF64(a),
                    MathIntrinsic::Sqrt => IntrinsicOp::MathSqrtF64(a),
                    MathIntrinsic::Floor => IntrinsicOp::MathFloorF64(a),
                    MathIntrinsic::Ceil => IntrinsicOp::MathCeilF64(a),
                    MathIntrinsic::Trunc => IntrinsicOp::MathTruncF64(a),
                    _ => unreachable!(),
                };
                let res = self.b.emit_val(Op::Intrinsic(iop), None);
                self.box_set_f64(dst, res);
            }
            MathIntrinsic::Imul => {
                if argc < 2 {
                    return Err(BuildFailure::Unsupported);
                }
                let a = self.guard_unbox_i32_val(self.frame.state[args_start], fs);
                let b = self.guard_unbox_i32_val(self.frame.state[args_start + 1], fs);
                let res = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::MathImulI32(a, b)), None);
                self.box_set_i32(dst, res);
            }
            MathIntrinsic::Clz32 => {
                if argc < 1 {
                    return Err(BuildFailure::Unsupported);
                }
                let a = self.guard_unbox_i32_val(self.frame.state[args_start], fs);
                let res = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::MathClz32I32(a)), None);
                self.box_set_i32(dst, res);
            }
        }
        Ok(())
    }
}

/// Checks whether a `RegExp.prototype.exec` result stored in `dst` is consumed solely by a
/// same-block `null` comparison or boolean test within the next few instructions and is dead
/// thereafter (e.g. `const m = re.exec(s); if (m === null) ...`).
fn is_result_only_null_or_bool_tested(
    block_tail: &[DecodedInst],
    dst: RegisterOperand,
    live_in: &FxHashMap<u32, u128>,
    reg_count: usize,
) -> bool {
    let is_dead_at = |pc: u32, reg: usize| -> bool {
        if reg >= reg_count || reg >= 128 {
            return false;
        }
        let mask = live_in.get(&pc).copied().unwrap_or(u128::MAX);
        ((mask >> reg) & 1) == 0
    };
    let mut tracked = usize::from(dst);
    let mut null_mask: u128 = 0;
    for item in block_tail.iter().take(4) {
        match item.instr {
            Instruction::StoreNull { dst: nd } => {
                let n = usize::from(nd);
                if n == tracked {
                    return true;
                }
                if n < 128 {
                    null_mask |= 1u128 << n;
                }
            }
            Instruction::Move { dst: md, src: ms } => {
                let (d, s) = (usize::from(md), usize::from(ms));
                if d < 128 {
                    if s < 128 && ((null_mask >> s) & 1) != 0 {
                        null_mask |= 1u128 << d;
                    } else {
                        null_mask &= !(1u128 << d);
                    }
                }
                if s == tracked {
                    if !is_dead_at(item.next_pc, tracked) {
                        return false;
                    }
                    tracked = d;
                } else if d == tracked {
                    return true;
                }
            }
            Instruction::StrictEq {
                dst: cd, lhs, rhs, ..
            }
            | Instruction::StrictNotEq {
                dst: cd, lhs, rhs, ..
            }
            | Instruction::Eq {
                dst: cd, lhs, rhs, ..
            }
            | Instruction::NotEq {
                dst: cd, lhs, rhs, ..
            } => {
                let (l, r, d) = (usize::from(lhs), usize::from(rhs), usize::from(cd));
                let l_null = l < 128 && ((null_mask >> l) & 1) != 0;
                let r_null = r < 128 && ((null_mask >> r) & 1) != 0;
                if (l == tracked && r_null) || (r == tracked && l_null) {
                    return d == tracked || is_dead_at(item.next_pc, tracked);
                }
                return false;
            }
            Instruction::JumpIfNotEqual { address, lhs, rhs } => {
                let (l, r) = (usize::from(lhs), usize::from(rhs));
                let l_null = l < 128 && ((null_mask >> l) & 1) != 0;
                let r_null = r < 128 && ((null_mask >> r) & 1) != 0;
                if (l == tracked && r_null) || (r == tracked && l_null) {
                    return is_dead_at(item.next_pc, tracked)
                        && is_dead_at(u32::from(address), tracked);
                }
                return false;
            }
            Instruction::JumpIfTrue { address, value }
            | Instruction::JumpIfFalse { address, value }
            | Instruction::JumpIfNullOrUndefined { address, value } => {
                if usize::from(value) == tracked {
                    return is_dead_at(item.next_pc, tracked)
                        && is_dead_at(u32::from(address), tracked);
                }
                return false;
            }
            Instruction::LogicalNot { value } => {
                return usize::from(value) == tracked;
            }
            _ => return false,
        }
    }
    false
}

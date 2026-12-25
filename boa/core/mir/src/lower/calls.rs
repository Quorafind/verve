//! Lowering of runtime, JS, and native calls, write-barrier slow paths, and post-call checks.

use boa_jit_abi::{
    FALSE_BITS, FORWARDING_BIT, HEAP_STRING_TAG, IMMIX_BLOCK_SIZE, IMMIX_LOGGED_BITMAP_OFFSET,
    IMMIX_MARK_BITMAP_OFFSET, IMMIX_PREFIX_SLAB_BIT, IMMIX_SIDE_TABLE_PTR_OFFSET, INT32_TAG,
    JS_STRING_KIND_LATIN1_SEQ, JS_STRING_KIND_OFFSET, JS_STRING_KIND_STATIC, JS_STRING_LEN_OFFSET,
    JS_STRING_SEQ_DATA_OFFSET, JS_STRING_STATIC_LATIN1_PTR_OFFSET, MAX_T2_SELF_RECURSION, RawValue,
    RuntimeFn, STRING_CELL_DATA_OFFSET, STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET,
    STRING_CELL_LEN_OFFSET, STRING_TAG, Status, TRUE_BITS, UNDEFINED_BITS, jit_context_offsets,
};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I8, I32, I64};
use cranelift_codegen::ir::{
    BlockArg, InstBuilder, MemFlagsData, SigRef, StackSlotData, StackSlotKind, Value,
};

use crate::index::{BuiltinId, FsId, ValueId};
use crate::ir::{CallTarget, ConstVal, Def, DeoptReason, Op};

use super::{EntryMode, LowerError, Lowerer, ValRes, jcx_offset};

const WB_SPECIAL_MASK: i64 = 0x3;
const BLOCK_OFF_MASK: i64 = 0x7FFF;
const _: () = {
    assert!((FORWARDING_BIT | IMMIX_PREFIX_SLAB_BIT) == 0x3);
    assert!(IMMIX_BLOCK_SIZE - 1 == 0x7FFF);
};

impl Lowerer<'_, '_> {
    pub(super) fn emit_requests_poll(&mut self) {
        let req_ptr = self
            .cached_req_ptr
            .unwrap_or_else(|| self.load_jcx_ptr(jit_context_offsets::REQUESTS_FLAGS_PTR));
        let flag = self
            .b
            .ins()
            .atomic_load(I8, MemFlagsData::trusted(), req_ptr);
        let (cold_bb, cont_bb) = (self.cold_block(), self.b.create_block());
        self.br_nz(flag, cold_bb, cont_bb);

        self.b.switch_to_block(cold_bb);
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        let load_fn_bb = self.cold_block();
        self.br_nz(table, load_fn_bb, cont_bb);

        self.b.switch_to_block(load_fn_bb);
        let fn_ptr = self.load_t(
            self.ptr_ty,
            table,
            jcx_offset(RuntimeFn::TieringCheck.table_byte_offset()),
        );
        let call_bb = self.cold_block();
        self.br_nz(fn_ptr, call_bb, cont_bb);

        self.b.switch_to_block(call_bb);
        let sig = self.runtime_call_sig(0);
        let call = self.b.ins().call_indirect(sig, fn_ptr, &[self.jcx]);
        self.meta.call_frame_states.push(None);
        let interrupted = self.b.inst_results(call)[0];
        let exit_bb = if matches!(self.mode, EntryMode::FastReg { .. }) {
            self.fast_reg_exit_block()
        } else {
            self.exception_exit_block()
        };
        self.br_nz(interrupted, exit_bb, cont_bb);

        self.b.switch_to_block(cont_bb);
    }

    pub(super) fn lower_call_self(&mut self, args: &[ValueId], fs: FsId) -> ValRes {
        self.emit_requests_poll();
        let entry = self.load_jcx_ptr(jit_context_offsets::SELF_ENTRY);
        let depth_off = jcx_offset(jit_context_offsets::SELF_DEPTH);
        let depth = self.load_t(I32, self.jcx, depth_off);
        let has_entry = self.b.ins().icmp_imm_s(IntCC::NotEqual, entry, 0);
        let depth_ok = self.b.ins().icmp_imm_s(
            IntCC::UnsignedLessThan,
            depth,
            i64::from(MAX_T2_SELF_RECURSION),
        );
        let can_call = self.b.ins().band(has_entry, depth_ok);
        let deopt_bb = self.register_deopt(fs, DeoptReason::GuardFail)?;
        let (call_bb, ok_bb) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(can_call, call_bb, &[], deopt_bb, &[]);

        self.b.switch_to_block(call_bb);
        let arg_bytes = u32::try_from(args.len().max(1).saturating_mul(8))
            .map_err(|_| LowerError::Cranelift("CallSelf argument buffer overflow".to_owned()))?;
        let args_slot = self.b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            arg_bytes,
            3,
        ));
        let ret_slot =
            self.b
                .create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        for (i, &arg) in args.iter().enumerate() {
            let v = self.clif_val(arg)?;
            let off = i32::try_from(i * 8)
                .map_err(|_| LowerError::Cranelift("CallSelf arg offset overflow".to_owned()))?;
            self.b.ins().stack_store(self.ptr_ty, v, args_slot, off);
        }
        let next_depth = self.b.ins().iadd_imm_s(depth, 1);
        self.store_t(next_depth, self.jcx, depth_off);

        let args_addr = self.b.ins().stack_addr(self.ptr_ty, args_slot, 0);
        let ret_addr = self.b.ins().stack_addr(self.ptr_ty, ret_slot, 0);
        let sig = self.self_call_sig();
        let call = self
            .b
            .ins()
            .call_indirect(sig, entry, &[self.jcx, args_addr, ret_addr]);
        let status = self.b.inst_results(call)[0];
        self.store_t(depth, self.jcx, depth_off);

        let is_ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, status, i64::from(Status::Ok as u32));
        let non_ok_bb = self.cold_block();
        self.b.ins().brif(is_ok, ok_bb, &[], non_ok_bb, &[]);

        self.b.switch_to_block(non_ok_bb);
        let is_exc =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, status, i64::from(Status::Exception as u32));
        let exc_bb = if self.func.try_exc_pc(fs).is_some() {
            deopt_bb
        } else {
            self.exception_exit_block()
        };
        self.b.ins().brif(is_exc, exc_bb, &[], deopt_bb, &[]);

        self.b.switch_to_block(ok_bb);
        Ok(self.b.ins().stack_load(self.ptr_ty, I64, ret_slot, 0))
    }

    /// Emits a read-only, GC-free, non-throwing runtime call (e.g. `TypeOf` / `StrictEq`) with
    /// no safepoint frame-state registration, exception check, or invalidation check.
    pub(super) fn lower_pure_runtime_call(&mut self, rt_fn: RuntimeFn, args: &[ValueId]) -> ValRes {
        let mut call_args = Vec::with_capacity(args.len() + 1);
        call_args.push(self.jcx);
        for &a in args {
            call_args.push(self.clif_val(a)?);
        }
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        let fn_ptr = self.load_t(self.ptr_ty, table, jcx_offset(rt_fn.table_byte_offset()));
        let sig_ref = self.runtime_call_sig(args.len());
        let call = self.b.ins().call_indirect(sig_ref, fn_ptr, &call_args);
        self.meta.call_frame_states.push(None);
        Ok(self.b.inst_results(call)[0])
    }

    /// Emits a GC-free runtime call that may only set `pending_exception` (never triggers GC or
    /// runs JS code that could invalidate `OptCode`, e.g. `Map`/`Set`/`WeakMap` helpers).
    fn lower_nogc_fallible_runtime_call(
        &mut self,
        rt_fn: RuntimeFn,
        args: &[ValueId],
        fs: FsId,
    ) -> ValRes {
        let mut call_args = Vec::with_capacity(args.len() + 1);
        call_args.push(self.jcx);
        for &a in args {
            call_args.push(self.clif_val(a)?);
        }
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        let fn_ptr = self.load_t(self.ptr_ty, table, jcx_offset(rt_fn.table_byte_offset()));
        let sig_ref = self.runtime_call_sig(args.len());
        let call = self.b.ins().call_indirect(sig_ref, fn_ptr, &call_args);
        let ret = self.b.inst_results(call)[0];
        self.meta.call_frame_states.push(None);
        self.emit_exception_check(fs)?;
        Ok(ret)
    }

    pub(super) fn lower_call_runtime(
        &mut self,
        rt_fn: RuntimeFn,
        args: &[ValueId],
        fs: FsId,
    ) -> ValRes {
        if matches!(
            rt_fn,
            RuntimeFn::MapGet
                | RuntimeFn::MapSet
                | RuntimeFn::MapHas
                | RuntimeFn::MapDelete
                | RuntimeFn::SetAdd
                | RuntimeFn::SetHas
                | RuntimeFn::SetDelete
                | RuntimeFn::WeakMapGet
                | RuntimeFn::WeakMapSet
                | RuntimeFn::WeakMapHas
                | RuntimeFn::WeakMapDelete
        ) {
            return self.lower_nogc_fallible_runtime_call(rt_fn, args, fs);
        }
        if rt_fn == RuntimeFn::ConstructGeneric {
            let (&ctor_vid, rest) = args.split_first().ok_or_else(|| {
                LowerError::Cranelift("ConstructGeneric requires constructor operand".to_owned())
            })?;
            let ctor = self.clif_val(ctor_vid)?;
            return self.emit_generic_construct(ctor, rest, fs);
        }
        if matches!(rt_fn, RuntimeFn::ConcatSlice | RuntimeFn::AddChain)
            && (args.len() == 3 || args.len() == 4)
        {
            return self.lower_inline_concat_short(rt_fn, args, fs);
        }
        if matches!(
            rt_fn,
            RuntimeFn::ConcatSlice | RuntimeFn::AddChain | RuntimeFn::StringAppendChain
        ) {
            let (args_ptr, arg_len) = self.pack_stack_args(args, "ConcatSlice")?;
            return self.emit_runtime_call_raw(rt_fn, &[args_ptr, arg_len], fs);
        }
        if rt_fn == RuntimeFn::ToNumber {
            if args.len() == 1 {
                return self.lower_inline_to_number(args[0]);
            }
            return self.lower_pure_runtime_call(rt_fn, args);
        }
        if rt_fn == RuntimeFn::AddGeneric && args.len() == 2 {
            return self.lower_inline_add_generic(args[0], args[1], fs);
        }
        if rt_fn == RuntimeFn::StringSlice && args.len() == 3 {
            let this = self.clif_val(args[0])?;
            let start = self.clif_val(args[1])?;
            let end = self.clif_val(args[2])?;
            return self.lower_inline_string_slice(this, start, end, fs);
        }
        if matches!(rt_fn, RuntimeFn::StringIndexOf | RuntimeFn::StringIncludes) && args.len() == 3
        {
            let this = self.clif_val(args[0])?;
            let needle = self.clif_val(args[1])?;
            let pos = self.clif_val(args[2])?;
            return self.lower_inline_string_index_of(
                this,
                needle,
                pos,
                rt_fn == RuntimeFn::StringIncludes,
                fs,
            );
        }
        if rt_fn == RuntimeFn::GetKeyedGeneric
            && args.len() == 3
            && let Def::Inst(mode_iid) = self.func.values[args[2]].def
            && matches!(
                self.func.insts[mode_iid].op,
                Op::Const(ConstVal::Raw(r)) if r == RawValue::from_i32(3)
            )
        {
            let obj = self.clif_val(args[0])?;
            let key = self.clif_val(args[1])?;
            let mode = self.clif_val(args[2])?;
            return self.lower_inline_dict_get(obj, key, mode, fs);
        }
        let raw_args: Vec<Value> = args
            .iter()
            .map(|&a| self.clif_val(a))
            .collect::<Result<_, _>>()?;
        self.emit_runtime_call_raw(rt_fn, &raw_args, fs)
    }

    /// Inline fast path for `RuntimeFn::ToNumber(arg)`: passes through `Int32` directly and
    /// parses 1..=8 digit Latin-1 `HeapString` decimal integers (`'0'..'9'`, value `0..=99_999_999`)
    /// into boxed `Int32` in registers without FFI overhead, falling back to `RuntimeFn::ToNumber`
    /// on any other value or non-digit byte (preserving exact ECMA-262 `StringToNumber` semantics).
    fn lower_inline_to_number(&mut self, arg_vid: ValueId) -> ValRes {
        let arg = self.clif_val(arg_vid)?;
        #[allow(clippy::cast_possible_truncation)]
        let i32_hi = i64::from((INT32_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);

        let chk_str_bb = self.b.create_block();
        let hs_bb = self.b.create_block();
        let loop_bb = self.b.create_block();
        self.b.append_block_param(loop_bb, self.ptr_ty);
        self.b.append_block_param(loop_bb, I32);
        self.b.append_block_param(loop_bb, I32);
        let step_bb = self.b.create_block();
        let box_bb = self.b.create_block();
        let slow_bb = self.cold_block();
        let done_bb = self.b.create_block();
        self.b.append_block_param(done_bb, I64);

        let top = self.b.ins().ushr_imm_s(arg, 48);
        let is_i32 = self.b.ins().icmp_imm_s(IntCC::Equal, top, i32_hi);
        self.b
            .ins()
            .brif(is_i32, done_bb, &[BlockArg::Value(arg)], chk_str_bb, &[]);

        self.b.switch_to_block(chk_str_bb);
        let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, top, hs_hi);
        self.b.ins().brif(is_hs, hs_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(hs_bb);
        let ptr = self.untag_pointer(arg);
        let flags = self.load_t(I32, ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let is_u16 = self
            .b
            .ins()
            .band_imm_s(flags, i64::from(STRING_CELL_FLAG_UTF16));
        let is_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, is_u16, 0);
        let len = self.load_t(I32, ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let len_m1 = self.b.ins().iadd_imm_s(len, -1);
        let len_ok = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, len_m1, 8);
        let ok = self.b.ins().band(is_l1, len_ok);
        let data_ptr = self
            .b
            .ins()
            .iadd_imm_s(ptr, i64::try_from(STRING_CELL_DATA_OFFSET).unwrap_or(16));
        let zero32 = self.b.ins().iconst(I32, 0);
        self.b.ins().brif(
            ok,
            loop_bb,
            &[
                BlockArg::Value(data_ptr),
                BlockArg::Value(len),
                BlockArg::Value(zero32),
            ],
            slow_bb,
            &[],
        );

        self.b.switch_to_block(loop_bb);
        let cur_p = self.b.block_params(loop_bb)[0];
        let rem = self.b.block_params(loop_bb)[1];
        let acc = self.b.block_params(loop_bb)[2];
        let ch8 = self.load_t(I8, cur_p, 0);
        let ch32 = self.b.ins().uextend(I32, ch8);
        let digit = self.b.ins().iadd_imm_s(ch32, -i64::from(b'0'));
        let is_digit = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, digit, 10);
        self.b.ins().brif(is_digit, step_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(step_bb);
        let acc10 = self.b.ins().imul_imm_s(acc, 10);
        let next_acc = self.b.ins().iadd(acc10, digit);
        let next_p = self.b.ins().iadd_imm_s(cur_p, 1);
        let next_rem = self.b.ins().iadd_imm_s(rem, -1);
        let more = self.b.ins().icmp_imm_s(IntCC::NotEqual, next_rem, 0);
        self.b.ins().brif(
            more,
            loop_bb,
            &[
                BlockArg::Value(next_p),
                BlockArg::Value(next_rem),
                BlockArg::Value(next_acc),
            ],
            box_bb,
            &[],
        );

        self.b.switch_to_block(box_bb);
        let acc64 = self.b.ins().uextend(I64, next_acc);
        let tag = self.iconst64(INT32_TAG);
        let boxed = self.b.ins().bor(tag, acc64);
        self.b.ins().jump(done_bb, &[BlockArg::Value(boxed)]);

        self.b.switch_to_block(slow_bb);
        let slow_res = self.lower_pure_runtime_call(RuntimeFn::ToNumber, &[arg_vid])?;
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    /// O25 inline TLAB fast paths for `RuntimeFn::AddGeneric`:
    /// - `HeapString(Latin1, 1..=8B) + Int32(0..=999_999)` (e.g. `'k' + i`, `'item ' + idx`)
    /// - `HeapString(Latin1, 1..=8B) + HeapString(Latin1, 1..=8B)` (e.g. `path + '/'`, `a + b`)
    ///
    /// Allocates the resulting `StringCell` directly from the live `JitContext::bump` window with
    /// zero FFI overhead and falls back to `RuntimeFn::AddGeneric` on any mismatch or TLAB miss.
    #[allow(clippy::too_many_lines)]
    fn lower_inline_add_generic(&mut self, lhs_vid: ValueId, rhs_vid: ValueId, fs: FsId) -> ValRes {
        let lhs = self.clif_val(lhs_vid)?;
        let rhs = self.clif_val(rhs_vid)?;
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let i32_hi = i64::from((INT32_TAG >> 48) as u16);

        let const_lhs_ptr = match self.func.values[lhs_vid].def {
            Def::Inst(iid) => match self.func.insts[iid].op {
                Op::Const(ConstVal::Raw(raw)) if raw.tag() == boa_jit_abi::ValueTag::HeapString => {
                    raw.as_pointer_addr()
                }
                _ => None,
            },
            Def::Param(..) => None,
        };

        let lhs_check_bb = self.b.create_block();
        let rhs_dispatch_bb = self.b.create_block();
        let int_check_bb = self.b.create_block();
        let int_alloc_bb = self.b.create_block();
        let int_pair_bb = self.b.create_block();
        let int_tail_bb = self.b.create_block();
        let int_last_bb = self.b.create_block();
        let str_check_bb = self.b.create_block();
        let str_len_bb = self.b.create_block();
        let str_alloc_bb = self.b.create_block();
        let str_hi_bb = self.b.create_block();
        let slow_bb = self.cold_block();
        let done_bb = self.b.create_block();

        self.b.append_block_param(int_pair_bb, I32);
        self.b.append_block_param(int_pair_bb, I64);
        self.b.append_block_param(int_tail_bb, I32);
        self.b.append_block_param(int_tail_bb, I64);
        self.b.append_block_param(done_bb, I64);

        if const_lhs_ptr.is_some() {
            self.b.ins().jump(lhs_check_bb, &[]);
        } else {
            let lhs_top = self.b.ins().ushr_imm_s(lhs, 48);
            let lhs_is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, lhs_top, hs_hi);
            self.b
                .ins()
                .brif(lhs_is_hs, lhs_check_bb, &[], slow_bb, &[]);
        }

        // Validate `lhs` is a Latin-1 `StringCell` with `1 <= len <= 8`.
        self.b.switch_to_block(lhs_check_bb);
        let lhs_ptr = if let Some(addr) = const_lhs_ptr {
            self.iconst64(addr as u64)
        } else {
            self.untag_pointer(lhs)
        };
        let lhs_flags = self.load_t(I32, lhs_ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let lhs_utf16 = self
            .b
            .ins()
            .band_imm_s(lhs_flags, i64::from(STRING_CELL_FLAG_UTF16));
        let lhs_is_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, lhs_utf16, 0);
        let lhs_len = self.load_t(I32, lhs_ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let lhs_len_m1 = self.b.ins().iadd_imm_s(lhs_len, -1);
        let lhs_short = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, lhs_len_m1, 8);
        let lhs_ok = self.b.ins().band(lhs_is_l1, lhs_short);
        self.b
            .ins()
            .brif(lhs_ok, rhs_dispatch_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(rhs_dispatch_bb);
        let rhs_top = self.b.ins().ushr_imm_s(rhs, 48);
        let rhs_is_i32 = self.b.ins().icmp_imm_s(IntCC::Equal, rhs_top, i32_hi);
        self.b
            .ins()
            .brif(rhs_is_i32, int_check_bb, &[], str_check_bb, &[]);

        // Fast path A: `HeapString(Latin1, 1..=8) + Int32(0..=999_999)`.
        self.b.switch_to_block(int_check_bb);
        let n = self.b.ins().ireduce(I32, rhs);
        let n_ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, n, 1_000_000);
        self.b.ins().brif(n_ok, int_alloc_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(int_alloc_bb);
        let mut digits = self.b.ins().iconst(I32, 1);
        for thresh in [10i64, 100, 1_000, 10_000, 100_000] {
            let ge = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, n, thresh);
            let inc = self.b.ins().uextend(I32, ge);
            digits = self.b.ins().iadd(digits, inc);
        }
        let int_total = self.b.ins().iadd(lhs_len, digits);
        let int_total64 = self.b.ins().uextend(I64, int_total);
        let int_bytes_raw = self.b.ins().iadd_imm_s(
            int_total64,
            i64::try_from(STRING_CELL_DATA_OFFSET + 7).unwrap_or(23),
        );
        let int_alloc_bytes = self.b.ins().band_imm_s(int_bytes_raw, !7i64);
        let int_cursor = self.load_jcx_ptr(jit_context_offsets::CURSOR);
        let int_limit = self.load_jcx_ptr(jit_context_offsets::LIMIT);
        let int_next = self.b.ins().iadd(int_cursor, int_alloc_bytes);
        let int_nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, int_cursor, 0);
        let int_ge = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, int_next, int_cursor);
        let int_le = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, int_next, int_limit);
        let int_fit = self.b.ins().band(int_nz, int_ge);
        let int_fit = self.b.ins().band(int_fit, int_le);

        let int_write_bb = self.b.create_block();
        self.b.ins().brif(int_fit, int_write_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(int_write_bb);
        self.store_t(int_next, self.jcx, jcx_offset(jit_context_offsets::CURSOR));
        let int_hdr_raw = self.load_t(I64, lhs_ptr, 0);
        let int_hdr = self.b.ins().band_imm_s(int_hdr_raw, !7i64);
        self.store_t(int_hdr, int_cursor, 0);
        self.store_t(int_total, int_cursor, jcx_offset(STRING_CELL_LEN_OFFSET));
        let zero32 = self.b.ins().iconst(I32, 0);
        self.store_t(zero32, int_cursor, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let int_lhs_word = self.load_t(I64, lhs_ptr, jcx_offset(STRING_CELL_DATA_OFFSET));
        self.store_t(
            int_lhs_word,
            int_cursor,
            jcx_offset(STRING_CELL_DATA_OFFSET),
        );
        let int_lhs_len64 = self.b.ins().uextend(I64, lhs_len);
        let int_data_base = self.b.ins().iadd_imm_s(
            int_cursor,
            i64::try_from(STRING_CELL_DATA_OFFSET).unwrap_or(16),
        );
        let int_stop_ptr = self.b.ins().iadd(int_data_base, int_lhs_len64);
        let int_end_ptr = self.b.ins().iadd(int_data_base, int_total64);
        let hs_tag = self.iconst64(HEAP_STRING_TAG);
        let int_tagged = self.b.ins().bor(int_cursor, hs_tag);
        let int_stop_p1 = self.b.ins().iadd_imm_s(int_stop_ptr, 1);
        let has_pair = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThan, int_end_ptr, int_stop_p1);
        self.b.ins().brif(
            has_pair,
            int_pair_bb,
            &[BlockArg::Value(n), BlockArg::Value(int_end_ptr)],
            int_tail_bb,
            &[BlockArg::Value(n), BlockArg::Value(int_end_ptr)],
        );

        // Emit 2 decimal digits per iteration (`div 100`) to halve loop iterations and mispredicts.
        self.b.switch_to_block(int_pair_bb);
        let p_n = self.b.block_params(int_pair_bb)[0];
        let p_cur = self.b.block_params(int_pair_bb)[1];
        let p_next2 = self.b.ins().iadd_imm_s(p_cur, -2);
        let q100 = self.b.ins().udiv_imm_u(p_n, 100);
        let q100_mul = self.b.ins().imul_imm_s(q100, 100);
        let rem100 = self.b.ins().isub(p_n, q100_mul);
        let d1 = self.b.ins().udiv_imm_u(rem100, 10);
        let d1_10 = self.b.ins().imul_imm_s(d1, 10);
        let d0 = self.b.ins().isub(rem100, d1_10);
        let ch1 = self.b.ins().iadd_imm_s(d1, i64::from(b'0'));
        let ch0 = self.b.ins().iadd_imm_s(d0, i64::from(b'0'));
        let ch1_8 = self.b.ins().ireduce(I8, ch1);
        let ch0_8 = self.b.ins().ireduce(I8, ch0);
        self.store_t(ch1_8, p_next2, 0);
        self.store_t(ch0_8, p_next2, 1);
        let more_pair = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThan, p_next2, int_stop_p1);
        self.b.ins().brif(
            more_pair,
            int_pair_bb,
            &[BlockArg::Value(q100), BlockArg::Value(p_next2)],
            int_tail_bb,
            &[BlockArg::Value(q100), BlockArg::Value(p_next2)],
        );

        self.b.switch_to_block(int_tail_bb);
        let t_n = self.b.block_params(int_tail_bb)[0];
        let t_p = self.b.block_params(int_tail_bb)[1];
        let has_last = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThan, t_p, int_stop_ptr);
        self.b.ins().brif(
            has_last,
            int_last_bb,
            &[],
            done_bb,
            &[BlockArg::Value(int_tagged)],
        );

        self.b.switch_to_block(int_last_bb);
        let last_ch = self.b.ins().iadd_imm_s(t_n, i64::from(b'0'));
        let last_ch8 = self.b.ins().ireduce(I8, last_ch);
        self.store_t(last_ch8, int_stop_ptr, 0);
        self.b.ins().jump(done_bb, &[BlockArg::Value(int_tagged)]);

        // Fast path B: `HeapString(Latin1, 1..=8) + HeapString(Latin1, 1..=8)`.
        self.b.switch_to_block(str_check_bb);
        let rhs_is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, rhs_top, hs_hi);
        self.b.ins().brif(rhs_is_hs, str_len_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(str_len_bb);
        let rhs_ptr = self.untag_pointer(rhs);
        let rhs_flags = self.load_t(I32, rhs_ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let rhs_utf16 = self
            .b
            .ins()
            .band_imm_s(rhs_flags, i64::from(STRING_CELL_FLAG_UTF16));
        let rhs_is_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, rhs_utf16, 0);
        let rhs_len = self.load_t(I32, rhs_ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let rhs_len_m1 = self.b.ins().iadd_imm_s(rhs_len, -1);
        let rhs_short = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, rhs_len_m1, 8);
        let rhs_ok = self.b.ins().band(rhs_is_l1, rhs_short);
        self.b.ins().brif(rhs_ok, str_alloc_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(str_alloc_bb);
        let str_total = self.b.ins().iadd(lhs_len, rhs_len);
        let str_total64 = self.b.ins().uextend(I64, str_total);
        let str_bytes_raw = self.b.ins().iadd_imm_s(
            str_total64,
            i64::try_from(STRING_CELL_DATA_OFFSET + 7).unwrap_or(23),
        );
        let str_alloc_bytes = self.b.ins().band_imm_s(str_bytes_raw, !7i64);
        let str_cursor = self.load_jcx_ptr(jit_context_offsets::CURSOR);
        let str_limit = self.load_jcx_ptr(jit_context_offsets::LIMIT);
        let str_next = self.b.ins().iadd(str_cursor, str_alloc_bytes);
        let str_nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, str_cursor, 0);
        let str_ge = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, str_next, str_cursor);
        let str_le = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, str_next, str_limit);
        let str_fit = self.b.ins().band(str_nz, str_ge);
        let str_fit = self.b.ins().band(str_fit, str_le);

        let str_write_bb = self.b.create_block();
        self.b.ins().brif(str_fit, str_write_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(str_write_bb);
        self.store_t(str_next, self.jcx, jcx_offset(jit_context_offsets::CURSOR));
        let str_hdr_raw = self.load_t(I64, lhs_ptr, 0);
        let str_hdr = self.b.ins().band_imm_s(str_hdr_raw, !7i64);
        self.store_t(str_hdr, str_cursor, 0);
        self.store_t(str_total, str_cursor, jcx_offset(STRING_CELL_LEN_OFFSET));
        let str_zero32 = self.b.ins().iconst(I32, 0);
        self.store_t(str_zero32, str_cursor, jcx_offset(STRING_CELL_FLAGS_OFFSET));

        let lhs_w = self.load_t(I64, lhs_ptr, jcx_offset(STRING_CELL_DATA_OFFSET));
        let rhs_w = self.load_t(I64, rhs_ptr, jcx_offset(STRING_CELL_DATA_OFFSET));
        let is_l8 = self.b.ins().icmp_imm_s(IntCC::Equal, lhs_len, 8);
        let zero64 = self.iconst64(0);
        let one64 = self.iconst64(1);
        let sixty_four = self.iconst64(64);
        let str_lhs_len64 = self.b.ins().uextend(I64, lhs_len);
        let raw_shift_lo = self.b.ins().ishl_imm_s(str_lhs_len64, 3);
        let safe_shift_lo = self.b.ins().select(is_l8, zero64, raw_shift_lo);
        let raw_shift_hi = self.b.ins().isub(sixty_four, safe_shift_lo);
        let safe_shift_hi = self.b.ins().select(is_l8, zero64, raw_shift_hi);
        let lo_mask_p1 = self.b.ins().ishl(one64, safe_shift_lo);
        let lo_mask = self.b.ins().iadd_imm_s(lo_mask_p1, -1);
        let lhs_masked = self.b.ins().band(lhs_w, lo_mask);
        let rhs_shifted_lo = self.b.ins().ishl(rhs_w, safe_shift_lo);
        let lo_comb = self.b.ins().bor(lhs_masked, rhs_shifted_lo);
        let hi_comb = self.b.ins().ushr(rhs_w, safe_shift_hi);
        let lo_word = self.b.ins().select(is_l8, lhs_w, lo_comb);
        let hi_word = self.b.ins().select(is_l8, rhs_w, hi_comb);
        self.store_t(lo_word, str_cursor, jcx_offset(STRING_CELL_DATA_OFFSET));

        let str_hs_tag = self.iconst64(HEAP_STRING_TAG);
        let str_tagged = self.b.ins().bor(str_cursor, str_hs_tag);
        let needs_hi = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThan, str_total, 8);
        self.b.ins().brif(
            needs_hi,
            str_hi_bb,
            &[],
            done_bb,
            &[BlockArg::Value(str_tagged)],
        );

        self.b.switch_to_block(str_hi_bb);
        self.store_t(hi_word, str_cursor, jcx_offset(STRING_CELL_DATA_OFFSET + 8));
        self.b.ins().jump(done_bb, &[BlockArg::Value(str_tagged)]);

        self.b.switch_to_block(slow_bb);
        let slow_res = self.emit_runtime_call_raw(RuntimeFn::AddGeneric, &[lhs, rhs], fs)?;
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    /// Inline TLAB fast path for 3–4 segment `RuntimeFn::ConcatSlice` / `RuntimeFn::AddChain`
    /// combining short Latin-1 `HeapString`s (`0..=32B`) and non-negative `Int32`s (`0..=999_999`)
    /// into a single nursery `StringCell` (`2..=64B`) with zero FFI overhead.
    ///
    /// For left-associative `RuntimeFn::AddChain`, segment 0 MUST be a `HeapString` so numeric
    /// prefixes like `1 + 2 + "x"` always fall back to `slow_bb` (`"3x"`, never `"12x"`).
    #[allow(clippy::too_many_lines)]
    fn lower_inline_concat_short(
        &mut self,
        rt_fn: RuntimeFn,
        args: &[ValueId],
        fs: FsId,
    ) -> ValRes {
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let i32_hi = i64::from((INT32_TAG >> 48) as u16);
        let data_off = i64::try_from(STRING_CELL_DATA_OFFSET).unwrap_or(16);
        let is_add_chain = rt_fn == RuntimeFn::AddChain;

        let raw_args: Vec<Value> = args
            .iter()
            .map(|&a| self.clif_val(a))
            .collect::<Result<_, _>>()?;

        let slow_bb = self.cold_block();
        let done_bb = self.b.create_block();
        self.b.append_block_param(done_bb, I64);

        let mut hdr_val = self.iconst64(0);
        let mut total = self.b.ins().iconst(I32, 0);
        // `(is_int: I8, payload: I64, seg_len: I32, known_str: bool)`
        let mut parts: Vec<(Value, Value, Value, bool)> = Vec::with_capacity(raw_args.len());

        for (idx, &arg_val) in raw_args.iter().enumerate() {
            if idx == 0 && is_add_chain {
                let top = self.b.ins().ushr_imm_s(arg_val, 48);
                let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, top, hs_hi);
                let chk_bb = self.b.create_block();
                self.b.ins().brif(is_hs, chk_bb, &[], slow_bb, &[]);

                self.b.switch_to_block(chk_bb);
                let ptr = self.untag_pointer(arg_val);
                let flags = self.load_t(I32, ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
                let is_u16 = self
                    .b
                    .ins()
                    .band_imm_s(flags, i64::from(STRING_CELL_FLAG_UTF16));
                let is_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, is_u16, 0);
                let len = self.load_t(I32, ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
                let len_ok = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, len, 32);
                let ok = self.b.ins().band(is_l1, len_ok);
                let cont_bb = self.b.create_block();
                self.b.ins().brif(ok, cont_bb, &[], slow_bb, &[]);

                self.b.switch_to_block(cont_bb);
                let hdr_raw = self.load_t(I64, ptr, 0);
                hdr_val = self.b.ins().band_imm_s(hdr_raw, !7i64);
                let data_ptr = self.b.ins().iadd_imm_s(ptr, data_off);
                let zero8 = self.b.ins().iconst(I8, 0);
                parts.push((zero8, data_ptr, len, true));
                total = len;
                continue;
            }

            let need_hdr = !is_add_chain;
            let hs_bb = self.b.create_block();
            let int_chk_bb = self.b.create_block();
            let int_range_bb = self.b.create_block();
            let int_len_bb = self.b.create_block();
            let seg_merge_bb = self.b.create_block();
            self.b.append_block_param(seg_merge_bb, I8);
            self.b.append_block_param(seg_merge_bb, I64);
            self.b.append_block_param(seg_merge_bb, I32);
            if need_hdr {
                self.b.append_block_param(seg_merge_bb, I64);
            }

            let top = self.b.ins().ushr_imm_s(arg_val, 48);
            let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, top, hs_hi);
            self.b.ins().brif(is_hs, hs_bb, &[], int_chk_bb, &[]);

            self.b.switch_to_block(hs_bb);
            let ptr = self.untag_pointer(arg_val);
            let flags = self.load_t(I32, ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
            let is_u16 = self
                .b
                .ins()
                .band_imm_s(flags, i64::from(STRING_CELL_FLAG_UTF16));
            let is_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, is_u16, 0);
            let len = self.load_t(I32, ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
            let len_ok = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, len, 32);
            let hs_ok = self.b.ins().band(is_l1, len_ok);
            let hs_ok_bb = self.b.create_block();
            self.b.ins().brif(hs_ok, hs_ok_bb, &[], slow_bb, &[]);

            self.b.switch_to_block(hs_ok_bb);
            let data_ptr = self.b.ins().iadd_imm_s(ptr, data_off);
            let zero8 = self.b.ins().iconst(I8, 0);
            if need_hdr {
                let hdr_raw = self.load_t(I64, ptr, 0);
                let new_hdr = self.b.ins().band_imm_s(hdr_raw, !7i64);
                self.b.ins().jump(
                    seg_merge_bb,
                    &[
                        BlockArg::Value(zero8),
                        BlockArg::Value(data_ptr),
                        BlockArg::Value(len),
                        BlockArg::Value(new_hdr),
                    ],
                );
            } else {
                self.b.ins().jump(
                    seg_merge_bb,
                    &[
                        BlockArg::Value(zero8),
                        BlockArg::Value(data_ptr),
                        BlockArg::Value(len),
                    ],
                );
            }

            self.b.switch_to_block(int_chk_bb);
            let is_i32 = self.b.ins().icmp_imm_s(IntCC::Equal, top, i32_hi);
            self.b.ins().brif(is_i32, int_range_bb, &[], slow_bb, &[]);

            self.b.switch_to_block(int_range_bb);
            let n = self.b.ins().ireduce(I32, arg_val);
            let n_ok = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThan, n, 1_000_000);
            self.b.ins().brif(n_ok, int_len_bb, &[], slow_bb, &[]);

            self.b.switch_to_block(int_len_bb);
            let mut digits = self.b.ins().iconst(I32, 1);
            for thresh in [10i64, 100, 1_000, 10_000, 100_000] {
                let ge = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, n, thresh);
                let inc = self.b.ins().uextend(I32, ge);
                digits = self.b.ins().iadd(digits, inc);
            }
            let one8 = self.b.ins().iconst(I8, 1);
            let n64 = self.b.ins().uextend(I64, n);
            if need_hdr {
                self.b.ins().jump(
                    seg_merge_bb,
                    &[
                        BlockArg::Value(one8),
                        BlockArg::Value(n64),
                        BlockArg::Value(digits),
                        BlockArg::Value(hdr_val),
                    ],
                );
            } else {
                self.b.ins().jump(
                    seg_merge_bb,
                    &[
                        BlockArg::Value(one8),
                        BlockArg::Value(n64),
                        BlockArg::Value(digits),
                    ],
                );
            }

            self.b.switch_to_block(seg_merge_bb);
            let p_is_int = self.b.block_params(seg_merge_bb)[0];
            let p_payload = self.b.block_params(seg_merge_bb)[1];
            let p_len = self.b.block_params(seg_merge_bb)[2];
            if need_hdr {
                hdr_val = self.b.block_params(seg_merge_bb)[3];
            }
            parts.push((p_is_int, p_payload, p_len, false));
            total = if idx == 0 {
                p_len
            } else {
                self.b.ins().iadd(total, p_len)
            };
        }

        // Require `2 <= total <= 64` (empty / 1-byte results fall back to canonical static strings),
        // valid `StringCell` header word, and live TLAB headroom.
        let total_m2 = self.b.ins().iadd_imm_s(total, -2);
        let mut fit_ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, total_m2, 62);
        if !is_add_chain {
            let has_hdr = self.b.ins().icmp_imm_s(IntCC::NotEqual, hdr_val, 0);
            fit_ok = self.b.ins().band(fit_ok, has_hdr);
        }
        let total64 = self.b.ins().uextend(I64, total);
        let bytes_raw = self.b.ins().iadd_imm_s(
            total64,
            i64::try_from(STRING_CELL_DATA_OFFSET + 7).unwrap_or(23),
        );
        let alloc_bytes = self.b.ins().band_imm_s(bytes_raw, !7i64);
        let cursor = self.load_jcx_ptr(jit_context_offsets::CURSOR);
        let limit = self.load_jcx_ptr(jit_context_offsets::LIMIT);
        let next = self.b.ins().iadd(cursor, alloc_bytes);
        let cur_nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, cursor, 0);
        let cur_ge = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, next, cursor);
        let cur_le = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, next, limit);
        fit_ok = self.b.ins().band(fit_ok, cur_nz);
        fit_ok = self.b.ins().band(fit_ok, cur_ge);
        fit_ok = self.b.ins().band(fit_ok, cur_le);

        let write_bb = self.b.create_block();
        self.b.ins().brif(fit_ok, write_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(write_bb);
        self.store_t(next, self.jcx, jcx_offset(jit_context_offsets::CURSOR));
        self.store_t(hdr_val, cursor, 0);
        self.store_t(total, cursor, jcx_offset(STRING_CELL_LEN_OFFSET));
        let zero32 = self.b.ins().iconst(I32, 0);
        self.store_t(zero32, cursor, jcx_offset(STRING_CELL_FLAGS_OFFSET));

        let mut dst_ptr = self.b.ins().iadd_imm_s(cursor, data_off);
        for (is_int, payload, seg_len, known_str) in parts {
            let seg_done_bb = self.b.create_block();
            self.b.append_block_param(seg_done_bb, I64);

            let str_bb = self.b.create_block();
            if known_str {
                self.b.ins().jump(str_bb, &[]);
            } else {
                let int_bb = self.b.create_block();
                let int_loop_bb = self.b.create_block();
                self.b.append_block_param(int_loop_bb, I32);
                self.b.append_block_param(int_loop_bb, I64);
                self.b.ins().brif(is_int, int_bb, &[], str_bb, &[]);

                self.b.switch_to_block(int_bb);
                let seg_len64 = self.b.ins().uextend(I64, seg_len);
                let seg_end = self.b.ins().iadd(dst_ptr, seg_len64);
                let n0 = self.b.ins().ireduce(I32, payload);
                self.b.ins().jump(
                    int_loop_bb,
                    &[BlockArg::Value(n0), BlockArg::Value(seg_end)],
                );

                self.b.switch_to_block(int_loop_bb);
                let cur_n = self.b.block_params(int_loop_bb)[0];
                let cur_p = self.b.block_params(int_loop_bb)[1];
                let p_next = self.b.ins().iadd_imm_s(cur_p, -1);
                let q = self.b.ins().udiv_imm_u(cur_n, 10);
                let q10 = self.b.ins().imul_imm_s(q, 10);
                let rem = self.b.ins().isub(cur_n, q10);
                let ch32 = self.b.ins().iadd_imm_s(rem, i64::from(b'0'));
                let ch8 = self.b.ins().ireduce(I8, ch32);
                self.store_t(ch8, p_next, 0);
                let more = self
                    .b
                    .ins()
                    .icmp(IntCC::UnsignedGreaterThan, p_next, dst_ptr);
                self.b.ins().brif(
                    more,
                    int_loop_bb,
                    &[BlockArg::Value(q), BlockArg::Value(p_next)],
                    seg_done_bb,
                    &[BlockArg::Value(seg_end)],
                );
            }

            self.b.switch_to_block(str_bb);
            let copy8_bb = self.b.create_block();
            let tail_chk_bb = self.b.create_block();
            let copy1_bb = self.b.create_block();
            for bb in [copy8_bb, tail_chk_bb, copy1_bb] {
                self.b.append_block_param(bb, I64);
                self.b.append_block_param(bb, I64);
                self.b.append_block_param(bb, I32);
            }
            let ge8 = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, seg_len, 8);
            self.b.ins().brif(
                ge8,
                copy8_bb,
                &[
                    BlockArg::Value(payload),
                    BlockArg::Value(dst_ptr),
                    BlockArg::Value(seg_len),
                ],
                tail_chk_bb,
                &[
                    BlockArg::Value(payload),
                    BlockArg::Value(dst_ptr),
                    BlockArg::Value(seg_len),
                ],
            );

            self.b.switch_to_block(copy8_bb);
            let s8 = self.b.block_params(copy8_bb)[0];
            let d8 = self.b.block_params(copy8_bb)[1];
            let r8 = self.b.block_params(copy8_bb)[2];
            let word = self.load_t(I64, s8, 0);
            self.store_t(word, d8, 0);
            let s8_n = self.b.ins().iadd_imm_s(s8, 8);
            let d8_n = self.b.ins().iadd_imm_s(d8, 8);
            let r8_n = self.b.ins().iadd_imm_s(r8, -8);
            let more8 = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, r8_n, 8);
            self.b.ins().brif(
                more8,
                copy8_bb,
                &[
                    BlockArg::Value(s8_n),
                    BlockArg::Value(d8_n),
                    BlockArg::Value(r8_n),
                ],
                tail_chk_bb,
                &[
                    BlockArg::Value(s8_n),
                    BlockArg::Value(d8_n),
                    BlockArg::Value(r8_n),
                ],
            );

            self.b.switch_to_block(tail_chk_bb);
            let st = self.b.block_params(tail_chk_bb)[0];
            let dt = self.b.block_params(tail_chk_bb)[1];
            let rt = self.b.block_params(tail_chk_bb)[2];
            let has_tail = self.b.ins().icmp_imm_s(IntCC::NotEqual, rt, 0);
            self.b.ins().brif(
                has_tail,
                copy1_bb,
                &[
                    BlockArg::Value(st),
                    BlockArg::Value(dt),
                    BlockArg::Value(rt),
                ],
                seg_done_bb,
                &[BlockArg::Value(dt)],
            );

            self.b.switch_to_block(copy1_bb);
            let s1 = self.b.block_params(copy1_bb)[0];
            let d1 = self.b.block_params(copy1_bb)[1];
            let r1 = self.b.block_params(copy1_bb)[2];
            let byte = self.load_t(I8, s1, 0);
            self.store_t(byte, d1, 0);
            let s1_n = self.b.ins().iadd_imm_s(s1, 1);
            let d1_n = self.b.ins().iadd_imm_s(d1, 1);
            let r1_n = self.b.ins().iadd_imm_s(r1, -1);
            let more1 = self.b.ins().icmp_imm_s(IntCC::NotEqual, r1_n, 0);
            self.b.ins().brif(
                more1,
                copy1_bb,
                &[
                    BlockArg::Value(s1_n),
                    BlockArg::Value(d1_n),
                    BlockArg::Value(r1_n),
                ],
                seg_done_bb,
                &[BlockArg::Value(d1_n)],
            );

            self.b.switch_to_block(seg_done_bb);
            dst_ptr = self.b.block_params(seg_done_bb)[0];
        }

        let hs_tag = self.iconst64(HEAP_STRING_TAG);
        let tagged = self.b.ins().bor(cursor, hs_tag);
        self.b.ins().jump(done_bb, &[BlockArg::Value(tagged)]);

        self.b.switch_to_block(slow_bb);
        let (args_ptr, arg_len) = self.pack_stack_args(args, "ConcatSlice")?;
        let slow_res = self.emit_runtime_call_raw(rt_fn, &[args_ptr, arg_len], fs)?;
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    /// Inline TLAB fast path for `RuntimeFn::StringSlice(this, start, end)`:
    /// handles Latin-1 `StringCell` (`HEAP_STRING_TAG`) and Latin-1 flat `JsString` (`STRING_TAG`)
    /// with non-negative `Int32` `start` and `undefined` / non-negative `Int32` `end`.
    /// - 1-byte slices return the immortal `PermSpace` char from `JitContext::perm_latin1_chars`
    ///   with zero allocation.
    /// - `2..=256`-byte slices allocate a `StringCell` directly from `JitContext::bump` and copy
    ///   via an 8-byte word loop plus byte tail with zero FFI/safepoint overhead.
    /// - Negative indices, empty slices, UTF-16 strings, `> 256`-byte slices, and TLAB overflow
    ///   fall back to `RuntimeFn::StringSlice`.
    #[allow(clippy::too_many_lines)]
    fn lower_inline_string_slice(
        &mut self,
        this: Value,
        start: Value,
        end: Value,
        fs: FsId,
    ) -> ValRes {
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let ext_hi = i64::from((STRING_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let i32_hi = i64::from((INT32_TAG >> 48) as u16);

        let hs_bb = self.b.create_block();
        let ext_tag_bb = self.b.create_block();
        let ext_bb = self.b.create_block();
        let ext_ok_bb = self.b.create_block();
        let idx_bb = self.b.create_block();
        let end_chk_bb = self.b.create_block();
        let end_i32_bb = self.b.create_block();
        let len_bb = self.b.create_block();
        let one_char_bb = self.b.create_block();
        let one_char_load_bb = self.b.create_block();
        let alloc_bb = self.b.create_block();
        let write_bb = self.b.create_block();
        let copy8_bb = self.b.create_block();
        let tail_chk_bb = self.b.create_block();
        let copy1_bb = self.b.create_block();
        let slow_bb = self.cold_block();
        let done_bb = self.b.create_block();

        self.b.append_block_param(idx_bb, I64); // src_data
        self.b.append_block_param(idx_bb, I32); // src_len
        self.b.append_block_param(idx_bb, I64); // shape_hdr
        self.b.append_block_param(len_bb, I32); // clamped end
        for bb in [copy8_bb, tail_chk_bb, copy1_bb] {
            self.b.append_block_param(bb, I64); // src_p
            self.b.append_block_param(bb, I64); // dst_p
            self.b.append_block_param(bb, I64); // rem
        }
        self.b.append_block_param(done_bb, I64);

        // Dispatch on `this` tag: Latin-1 `StringCell` vs Latin-1 flat `JsString`.
        let this_top = self.b.ins().ushr_imm_s(this, 48);
        let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, this_top, hs_hi);
        self.b.ins().brif(is_hs, hs_bb, &[], ext_tag_bb, &[]);

        self.b.switch_to_block(hs_bb);
        let hs_ptr = self.untag_pointer(this);
        let hs_flags = self.load_t(I32, hs_ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let hs_utf16 = self
            .b
            .ins()
            .band_imm_s(hs_flags, i64::from(STRING_CELL_FLAG_UTF16));
        let hs_is_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, hs_utf16, 0);
        let hs_len = self.load_t(I32, hs_ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let hs_len_ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, hs_len, 0);
        let hs_ok = self.b.ins().band(hs_is_l1, hs_len_ok);
        let hs_data = self
            .b
            .ins()
            .iadd_imm_s(hs_ptr, i64::try_from(STRING_CELL_DATA_OFFSET).unwrap_or(16));
        let hs_hdr_raw = self.load_t(I64, hs_ptr, 0);
        let hs_hdr = self.b.ins().band_imm_s(hs_hdr_raw, !7i64);
        self.b.ins().brif(
            hs_ok,
            idx_bb,
            &[
                BlockArg::Value(hs_data),
                BlockArg::Value(hs_len),
                BlockArg::Value(hs_hdr),
            ],
            slow_bb,
            &[],
        );

        self.b.switch_to_block(ext_tag_bb);
        let is_ext = self.b.ins().icmp_imm_s(IntCC::Equal, this_top, ext_hi);
        self.b.ins().brif(is_ext, ext_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(ext_bb);
        let ext_ptr = self.untag_pointer(this);
        let ext_kind = self.load_t(I8, ext_ptr, jcx_offset(JS_STRING_KIND_OFFSET));
        let ext_l1 =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, ext_kind, i64::from(JS_STRING_KIND_LATIN1_SEQ));
        let ext_table = self.load_jcx_ptr(jit_context_offsets::PERM_LATIN1_CHARS);
        let ext_has_tbl = self.b.ins().icmp_imm_s(IntCC::NotEqual, ext_table, 0);
        let ext_len64 = self.load_t(I64, ext_ptr, jcx_offset(JS_STRING_LEN_OFFSET));
        let ext_len_fit = self.b.ins().icmp_imm_s(
            IntCC::UnsignedLessThanOrEqual,
            ext_len64,
            i64::from(i32::MAX),
        );
        let ext_ok1 = self.b.ins().band(ext_l1, ext_has_tbl);
        let ext_ok = self.b.ins().band(ext_ok1, ext_len_fit);
        self.b.ins().brif(ext_ok, ext_ok_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(ext_ok_bb);
        let ext_len = self.b.ins().ireduce(I32, ext_len64);
        let ext_data = self.b.ins().iadd_imm_s(
            ext_ptr,
            i64::try_from(JS_STRING_SEQ_DATA_OFFSET).unwrap_or(64),
        );
        let c0_raw = self.load_t(I64, ext_table, 0);
        let c0_ptr = self.untag_pointer(c0_raw);
        let ext_hdr_raw = self.load_t(I64, c0_ptr, 0);
        let ext_hdr = self.b.ins().band_imm_s(ext_hdr_raw, !7i64);
        self.b.ins().jump(
            idx_bb,
            &[
                BlockArg::Value(ext_data),
                BlockArg::Value(ext_len),
                BlockArg::Value(ext_hdr),
            ],
        );

        // Validate `start` is non-negative `Int32` strictly `< src_len` (`UnsignedLessThan` checks both).
        self.b.switch_to_block(idx_bb);
        let src_data = self.b.block_params(idx_bb)[0];
        let src_len = self.b.block_params(idx_bb)[1];
        let shape_hdr = self.b.block_params(idx_bb)[2];
        let start_top = self.b.ins().ushr_imm_s(start, 48);
        let start_is_i32 = self.b.ins().icmp_imm_s(IntCC::Equal, start_top, i32_hi);
        let start_i32 = self.b.ins().ireduce(I32, start);
        let start_in = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThan, start_i32, src_len);
        let start_ok = self.b.ins().band(start_is_i32, start_in);
        self.b.ins().brif(start_ok, end_chk_bb, &[], slow_bb, &[]);

        // Decode `end`: `undefined` -> `src_len`, else non-negative `Int32` clamped to `src_len`.
        self.b.switch_to_block(end_chk_bb);
        let undef_v = self.iconst64(UNDEFINED_BITS);
        let end_is_undef = self.b.ins().icmp(IntCC::Equal, end, undef_v);
        self.b.ins().brif(
            end_is_undef,
            len_bb,
            &[BlockArg::Value(src_len)],
            end_i32_bb,
            &[],
        );

        self.b.switch_to_block(end_i32_bb);
        let end_top = self.b.ins().ushr_imm_s(end, 48);
        let end_is_i32 = self.b.ins().icmp_imm_s(IntCC::Equal, end_top, i32_hi);
        let end_i32 = self.b.ins().ireduce(I32, end);
        let end_nonneg = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, end_i32, 0);
        let end_ok = self.b.ins().band(end_is_i32, end_nonneg);
        let end_gt_len = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThan, end_i32, src_len);
        let clamped_end = self.b.ins().select(end_gt_len, src_len, end_i32);
        self.b.ins().brif(
            end_ok,
            len_bb,
            &[BlockArg::Value(clamped_end)],
            slow_bb,
            &[],
        );

        // Compute `slice_len = end - start`: `1` -> perm char table, `2..=256` -> TLAB copy.
        self.b.switch_to_block(len_bb);
        let end_val = self.b.block_params(len_bb)[0];
        let slice_len = self.b.ins().isub(end_val, start_i32);
        let is_one = self.b.ins().icmp_imm_s(IntCC::Equal, slice_len, 1);
        self.b.ins().brif(is_one, one_char_bb, &[], alloc_bb, &[]);

        self.b.switch_to_block(one_char_bb);
        let ch_table = self.load_jcx_ptr(jit_context_offsets::PERM_LATIN1_CHARS);
        self.br_nz(ch_table, one_char_load_bb, slow_bb);

        self.b.switch_to_block(one_char_load_bb);
        let s1_off = self.b.ins().uextend(I64, start_i32);
        let s1_ptr = self.b.ins().iadd(src_data, s1_off);
        let ch_byte = self.load_t(I8, s1_ptr, 0);
        let ch_idx = self.b.ins().uextend(I64, ch_byte);
        let ch_off = self.b.ins().ishl_imm_s(ch_idx, 3);
        let ch_slot = self.b.ins().iadd(ch_table, ch_off);
        let ch_bits = self.load_t(I64, ch_slot, 0);
        self.b.ins().jump(done_bb, &[BlockArg::Value(ch_bits)]);

        self.b.switch_to_block(alloc_bb);
        let len_m2 = self.b.ins().iadd_imm_s(slice_len, -2);
        let len_in_tlab = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, len_m2, 254);
        let slice_len64 = self.b.ins().uextend(I64, slice_len);
        let bytes_raw = self.b.ins().iadd_imm_s(
            slice_len64,
            i64::try_from(STRING_CELL_DATA_OFFSET + 7).unwrap_or(23),
        );
        let alloc_bytes = self.b.ins().band_imm_s(bytes_raw, !7i64);
        let cursor = self.load_jcx_ptr(jit_context_offsets::CURSOR);
        let limit = self.load_jcx_ptr(jit_context_offsets::LIMIT);
        let next = self.b.ins().iadd(cursor, alloc_bytes);
        let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, cursor, 0);
        let ge = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, next, cursor);
        let le = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, next, limit);
        let fit1 = self.b.ins().band(len_in_tlab, nz);
        let fit2 = self.b.ins().band(ge, le);
        let fit = self.b.ins().band(fit1, fit2);
        self.b.ins().brif(fit, write_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(write_bb);
        self.store_t(next, self.jcx, jcx_offset(jit_context_offsets::CURSOR));
        self.store_t(shape_hdr, cursor, 0);
        self.store_t(slice_len, cursor, jcx_offset(STRING_CELL_LEN_OFFSET));
        let zero32 = self.b.ins().iconst(I32, 0);
        self.store_t(zero32, cursor, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let start64 = self.b.ins().uextend(I64, start_i32);
        let src_p0 = self.b.ins().iadd(src_data, start64);
        let dst_p0 = self
            .b
            .ins()
            .iadd_imm_s(cursor, i64::try_from(STRING_CELL_DATA_OFFSET).unwrap_or(16));
        let hs_tag = self.iconst64(HEAP_STRING_TAG);
        let tagged = self.b.ins().bor(cursor, hs_tag);
        let has_word = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, slice_len64, 8);
        self.b.ins().brif(
            has_word,
            copy8_bb,
            &[
                BlockArg::Value(src_p0),
                BlockArg::Value(dst_p0),
                BlockArg::Value(slice_len64),
            ],
            tail_chk_bb,
            &[
                BlockArg::Value(src_p0),
                BlockArg::Value(dst_p0),
                BlockArg::Value(slice_len64),
            ],
        );

        self.b.switch_to_block(copy8_bb);
        let sp8 = self.b.block_params(copy8_bb)[0];
        let dp8 = self.b.block_params(copy8_bb)[1];
        let rem8 = self.b.block_params(copy8_bb)[2];
        let word = self.load_t(I64, sp8, 0);
        self.store_t(word, dp8, 0);
        let sp8_n = self.b.ins().iadd_imm_s(sp8, 8);
        let dp8_n = self.b.ins().iadd_imm_s(dp8, 8);
        let rem8_n = self.b.ins().iadd_imm_s(rem8, -8);
        let more8 = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, rem8_n, 8);
        self.b.ins().brif(
            more8,
            copy8_bb,
            &[
                BlockArg::Value(sp8_n),
                BlockArg::Value(dp8_n),
                BlockArg::Value(rem8_n),
            ],
            tail_chk_bb,
            &[
                BlockArg::Value(sp8_n),
                BlockArg::Value(dp8_n),
                BlockArg::Value(rem8_n),
            ],
        );

        self.b.switch_to_block(tail_chk_bb);
        let sp_t = self.b.block_params(tail_chk_bb)[0];
        let dp_t = self.b.block_params(tail_chk_bb)[1];
        let rem_t = self.b.block_params(tail_chk_bb)[2];
        let has_tail = self.b.ins().icmp_imm_s(IntCC::NotEqual, rem_t, 0);
        self.b.ins().brif(
            has_tail,
            copy1_bb,
            &[
                BlockArg::Value(sp_t),
                BlockArg::Value(dp_t),
                BlockArg::Value(rem_t),
            ],
            done_bb,
            &[BlockArg::Value(tagged)],
        );

        self.b.switch_to_block(copy1_bb);
        let sp1 = self.b.block_params(copy1_bb)[0];
        let dp1 = self.b.block_params(copy1_bb)[1];
        let rem1 = self.b.block_params(copy1_bb)[2];
        let b1 = self.load_t(I8, sp1, 0);
        self.store_t(b1, dp1, 0);
        let sp1_n = self.b.ins().iadd_imm_s(sp1, 1);
        let dp1_n = self.b.ins().iadd_imm_s(dp1, 1);
        let rem1_n = self.b.ins().iadd_imm_s(rem1, -1);
        let more1 = self.b.ins().icmp_imm_s(IntCC::NotEqual, rem1_n, 0);
        self.b.ins().brif(
            more1,
            copy1_bb,
            &[
                BlockArg::Value(sp1_n),
                BlockArg::Value(dp1_n),
                BlockArg::Value(rem1_n),
            ],
            done_bb,
            &[BlockArg::Value(tagged)],
        );

        self.b.switch_to_block(slow_bb);
        let slow_res =
            self.emit_runtime_call_raw(RuntimeFn::StringSlice, &[this, start, end], fs)?;
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    /// Inline single-byte Latin-1 scan fast path for `RuntimeFn::StringIndexOf` and
    /// `RuntimeFn::StringIncludes`:
    /// handles Latin-1 `StringCell` (`HEAP_STRING_TAG`) and flat Latin-1 `JsString` (`STRING_TAG`)
    /// haystacks searched with a 1-byte Latin-1 needle and `undefined` or `Int32` `pos`, avoiding
    /// FFI/safepoint overhead completely. Multi-byte needles, UTF-16 strings, and non-string
    /// arguments (including `RegExp` for `includes`) fall back to the runtime helper.
    #[allow(clippy::too_many_lines)]
    fn lower_inline_string_index_of(
        &mut self,
        this: Value,
        needle: Value,
        pos: Value,
        is_includes: bool,
        fs: FsId,
    ) -> ValRes {
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let ext_hi = i64::from((STRING_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let i32_hi = i64::from((INT32_TAG >> 48) as u16);

        let hay_hs_bb = self.b.create_block();
        let hay_ext_tag_bb = self.b.create_block();
        let hay_ext_bb = self.b.create_block();
        let hay_ext_ok_bb = self.b.create_block();
        let needle_bb = self.b.create_block();
        let needle_hs_bb = self.b.create_block();
        let needle_ext_tag_bb = self.b.create_block();
        let needle_ext_bb = self.b.create_block();
        let pos_bb = self.b.create_block();
        let pos_i32_bb = self.b.create_block();
        let scan_init_bb = self.b.create_block();
        let scan_loop_bb = self.b.create_block();
        let found_bb = self.b.create_block();
        let not_found_bb = self.b.create_block();
        let slow_bb = self.cold_block();
        let done_bb = self.b.create_block();

        self.b.append_block_param(needle_bb, I64); // hay_data
        self.b.append_block_param(needle_bb, I32); // hay_len
        self.b.append_block_param(pos_bb, I8); // target_byte
        self.b.append_block_param(scan_init_bb, I32); // start
        self.b.append_block_param(scan_loop_bb, I32); // idx
        self.b.append_block_param(found_bb, I32); // found idx
        self.b.append_block_param(done_bb, I64); // result

        // 1. Decode Latin-1 haystack `(hay_data, hay_len)`.
        let this_top = self.b.ins().ushr_imm_s(this, 48);
        let this_is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, this_top, hs_hi);
        self.b
            .ins()
            .brif(this_is_hs, hay_hs_bb, &[], hay_ext_tag_bb, &[]);

        self.b.switch_to_block(hay_hs_bb);
        let h_ptr = self.untag_pointer(this);
        let h_flags = self.load_t(I32, h_ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let h_utf16 = self
            .b
            .ins()
            .band_imm_s(h_flags, i64::from(STRING_CELL_FLAG_UTF16));
        let h_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, h_utf16, 0);
        let h_len = self.load_t(I32, h_ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let h_len_ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, h_len, 0);
        let h_ok = self.b.ins().band(h_l1, h_len_ok);
        let h_data = self
            .b
            .ins()
            .iadd_imm_s(h_ptr, i64::try_from(STRING_CELL_DATA_OFFSET).unwrap_or(16));
        self.b.ins().brif(
            h_ok,
            needle_bb,
            &[BlockArg::Value(h_data), BlockArg::Value(h_len)],
            slow_bb,
            &[],
        );

        self.b.switch_to_block(hay_ext_tag_bb);
        let this_is_ext = self.b.ins().icmp_imm_s(IntCC::Equal, this_top, ext_hi);
        self.b
            .ins()
            .brif(this_is_ext, hay_ext_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(hay_ext_bb);
        let he_ptr = self.untag_pointer(this);
        let he_kind = self.load_t(I8, he_ptr, jcx_offset(JS_STRING_KIND_OFFSET));
        let he_l1 =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, he_kind, i64::from(JS_STRING_KIND_LATIN1_SEQ));
        let he_len64 = self.load_t(I64, he_ptr, jcx_offset(JS_STRING_LEN_OFFSET));
        let he_fit = self.b.ins().icmp_imm_s(
            IntCC::UnsignedLessThanOrEqual,
            he_len64,
            i64::from(i32::MAX),
        );
        let he_ok = self.b.ins().band(he_l1, he_fit);
        self.b.ins().brif(he_ok, hay_ext_ok_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(hay_ext_ok_bb);
        let he_len = self.b.ins().ireduce(I32, he_len64);
        let he_data = self.b.ins().iadd_imm_s(
            he_ptr,
            i64::try_from(JS_STRING_SEQ_DATA_OFFSET).unwrap_or(64),
        );
        self.b.ins().jump(
            needle_bb,
            &[BlockArg::Value(he_data), BlockArg::Value(he_len)],
        );

        // 2. Decode 1-byte Latin-1 `needle` into `target_byte`.
        self.b.switch_to_block(needle_bb);
        let hay_data = self.b.block_params(needle_bb)[0];
        let hay_len = self.b.block_params(needle_bb)[1];
        let n_top = self.b.ins().ushr_imm_s(needle, 48);
        let n_is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, n_top, hs_hi);
        self.b
            .ins()
            .brif(n_is_hs, needle_hs_bb, &[], needle_ext_tag_bb, &[]);

        self.b.switch_to_block(needle_hs_bb);
        let n_ptr = self.untag_pointer(needle);
        let n_flags = self.load_t(I32, n_ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let n_utf16 = self
            .b
            .ins()
            .band_imm_s(n_flags, i64::from(STRING_CELL_FLAG_UTF16));
        let n_l1 = self.b.ins().icmp_imm_s(IntCC::Equal, n_utf16, 0);
        let n_len = self.load_t(I32, n_ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let n_one = self.b.ins().icmp_imm_s(IntCC::Equal, n_len, 1);
        let n_ok = self.b.ins().band(n_l1, n_one);
        let n_b = self.load_t(I8, n_ptr, jcx_offset(STRING_CELL_DATA_OFFSET));
        self.b
            .ins()
            .brif(n_ok, pos_bb, &[BlockArg::Value(n_b)], slow_bb, &[]);

        self.b.switch_to_block(needle_ext_tag_bb);
        let n_is_ext = self.b.ins().icmp_imm_s(IntCC::Equal, n_top, ext_hi);
        self.b
            .ins()
            .brif(n_is_ext, needle_ext_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(needle_ext_bb);
        let ne_ptr = self.untag_pointer(needle);
        let ne_kind = self.load_t(I8, ne_ptr, jcx_offset(JS_STRING_KIND_OFFSET));
        let ne_len64 = self.load_t(I64, ne_ptr, jcx_offset(JS_STRING_LEN_OFFSET));
        let ne_one = self.b.ins().icmp_imm_s(IntCC::Equal, ne_len64, 1);
        let ne_l1 =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, ne_kind, i64::from(JS_STRING_KIND_LATIN1_SEQ));
        let ne_seq_ok = self.b.ins().band(ne_l1, ne_one);
        let ne_seq_bb = self.b.create_block();
        let ne_chk_static_bb = self.b.create_block();
        self.b
            .ins()
            .brif(ne_seq_ok, ne_seq_bb, &[], ne_chk_static_bb, &[]);

        self.b.switch_to_block(ne_seq_bb);
        let ne_b = self.load_t(I8, ne_ptr, jcx_offset(JS_STRING_SEQ_DATA_OFFSET));
        self.b.ins().jump(pos_bb, &[BlockArg::Value(ne_b)]);

        self.b.switch_to_block(ne_chk_static_bb);
        let ne_static =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, ne_kind, i64::from(JS_STRING_KIND_STATIC));
        let ne_static_ok = self.b.ins().band(ne_static, ne_one);
        let ne_static_bb = self.b.create_block();
        self.b
            .ins()
            .brif(ne_static_ok, ne_static_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(ne_static_bb);
        let ne_static_ptr =
            self.load_t(I64, ne_ptr, jcx_offset(JS_STRING_STATIC_LATIN1_PTR_OFFSET));
        let ne_static_nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, ne_static_ptr, 0);
        let ne_static_load_bb = self.b.create_block();
        self.b
            .ins()
            .brif(ne_static_nz, ne_static_load_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(ne_static_load_bb);
        let ne_sb = self.load_t(I8, ne_static_ptr, 0);
        self.b.ins().jump(pos_bb, &[BlockArg::Value(ne_sb)]);

        // 3. Decode & clamp `pos` (`undefined` or `Int32`).
        self.b.switch_to_block(pos_bb);
        let target_byte = self.b.block_params(pos_bb)[0];
        let undef_c = self.iconst64(UNDEFINED_BITS);
        let pos_undef = self.b.ins().icmp(IntCC::Equal, pos, undef_c);
        let zero32 = self.b.ins().iconst(I32, 0);
        self.b.ins().brif(
            pos_undef,
            scan_init_bb,
            &[BlockArg::Value(zero32)],
            pos_i32_bb,
            &[],
        );

        self.b.switch_to_block(pos_i32_bb);
        let pos_top = self.b.ins().ushr_imm_s(pos, 48);
        let pos_is_i32 = self.b.ins().icmp_imm_s(IntCC::Equal, pos_top, i32_hi);
        let pos_raw = self.b.ins().ireduce(I32, pos);
        let pos_neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, pos_raw, 0);
        let pos_nonneg = self.b.ins().select(pos_neg, zero32, pos_raw);
        let pos_gt = self
            .b
            .ins()
            .icmp(IntCC::SignedGreaterThan, pos_nonneg, hay_len);
        let pos_clamped = self.b.ins().select(pos_gt, hay_len, pos_nonneg);
        self.b.ins().brif(
            pos_is_i32,
            scan_init_bb,
            &[BlockArg::Value(pos_clamped)],
            slow_bb,
            &[],
        );

        // 4. Tight inline byte scan loop over `hay_data[start..hay_len]`.
        self.b.switch_to_block(scan_init_bb);
        let start = self.b.block_params(scan_init_bb)[0];
        let has_any = self.b.ins().icmp(IntCC::SignedLessThan, start, hay_len);
        self.b.ins().brif(
            has_any,
            scan_loop_bb,
            &[BlockArg::Value(start)],
            not_found_bb,
            &[],
        );

        self.b.switch_to_block(scan_loop_bb);
        let idx = self.b.block_params(scan_loop_bb)[0];
        let idx64 = self.b.ins().uextend(I64, idx);
        let byte_ptr = self.b.ins().iadd(hay_data, idx64);
        let ch = self.load_t(I8, byte_ptr, 0);
        let matched = self.b.ins().icmp(IntCC::Equal, ch, target_byte);
        let next_idx = self.b.ins().iadd_imm_s(idx, 1);
        let cont_bb = self.b.create_block();
        self.b
            .ins()
            .brif(matched, found_bb, &[BlockArg::Value(idx)], cont_bb, &[]);

        self.b.switch_to_block(cont_bb);
        let more = self.b.ins().icmp(IntCC::SignedLessThan, next_idx, hay_len);
        self.b.ins().brif(
            more,
            scan_loop_bb,
            &[BlockArg::Value(next_idx)],
            not_found_bb,
            &[],
        );

        self.b.switch_to_block(found_bb);
        let found_idx = self.b.block_params(found_bb)[0];
        let found_res = if is_includes {
            self.iconst64(TRUE_BITS)
        } else {
            let idx_u64 = self.b.ins().uextend(I64, found_idx);
            let i32_tag = self.iconst64(INT32_TAG);
            self.b.ins().bor(idx_u64, i32_tag)
        };
        self.b.ins().jump(done_bb, &[BlockArg::Value(found_res)]);

        self.b.switch_to_block(not_found_bb);
        let nf_res = if is_includes {
            self.iconst64(FALSE_BITS)
        } else {
            self.iconst64(INT32_TAG | 0xFFFF_FFFF)
        };
        self.b.ins().jump(done_bb, &[BlockArg::Value(nf_res)]);

        self.b.switch_to_block(slow_bb);
        let rt = if is_includes {
            RuntimeFn::StringIncludes
        } else {
            RuntimeFn::StringIndexOf
        };
        let slow_res = self.emit_runtime_call_raw(rt, &[this, needle, pos], fs)?;
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    pub(super) fn lower_call_js(
        &mut self,
        target: CallTarget,
        receiver: ValueId,
        args: &[ValueId],
        fs: FsId,
    ) -> ValRes {
        let callee = match target {
            CallTarget::Dynamic(vid) => self.clif_val(vid)?,
            CallTarget::Known(href) => self.load_heap_ref(href)?,
            CallTarget::Direct(fref) => self.b.ins().iconst(I64, i64::from(fref.raw())),
        };
        self.emit_generic_call(callee, receiver, args, fs)
    }

    pub(super) fn lower_call_native(
        &mut self,
        builtin: BuiltinId,
        receiver: ValueId,
        args: &[ValueId],
        fs: FsId,
    ) -> ValRes {
        let callee = self.b.ins().iconst(I64, i64::from(builtin.raw()));
        self.emit_generic_call(callee, receiver, args, fs)
    }

    fn emit_generic_call(
        &mut self,
        callee: Value,
        receiver: ValueId,
        args: &[ValueId],
        fs: FsId,
    ) -> ValRes {
        let recv = self.clif_val(receiver)?;
        let (args_ptr, arg_len) = self.pack_stack_args(args, "CallGeneric")?;
        self.emit_runtime_call_raw(
            RuntimeFn::CallGeneric,
            &[callee, recv, args_ptr, arg_len],
            fs,
        )
    }

    fn emit_generic_construct(&mut self, ctor: Value, args: &[ValueId], fs: FsId) -> ValRes {
        let (args_ptr, arg_len) = self.pack_stack_args(args, "ConstructGeneric")?;
        self.emit_runtime_call_raw(RuntimeFn::ConstructGeneric, &[ctor, args_ptr, arg_len], fs)
    }

    fn pack_stack_args(
        &mut self,
        args: &[ValueId],
        label: &str,
    ) -> Result<(Value, Value), LowerError> {
        let args_ptr = if args.is_empty() {
            self.b.ins().iconst(self.ptr_ty, 0)
        } else {
            let arg_bytes = u32::try_from(args.len().saturating_mul(8))
                .map_err(|_| LowerError::Cranelift(format!("{label} argument buffer overflow")))?;
            let args_slot = self.b.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                arg_bytes,
                3,
            ));
            for (i, &arg) in args.iter().enumerate() {
                let v = self.clif_val(arg)?;
                let off = i32::try_from(i * 8)
                    .map_err(|_| LowerError::Cranelift(format!("{label} arg offset overflow")))?;
                self.b.ins().stack_store(self.ptr_ty, v, args_slot, off);
            }
            self.b.ins().stack_addr(self.ptr_ty, args_slot, 0)
        };
        #[allow(clippy::cast_possible_wrap)]
        let arg_len = self.b.ins().iconst(I64, args.len() as i64);
        Ok((args_ptr, arg_len))
    }

    /// Emits a pure GC-safepoint call to `RuntimeFn::AllocSlow` without exception or lazy-deopt
    /// checks (`rt_t2_alloc_slow` only triggers GC + heap allocation and never throws or deopts).
    pub(super) fn emit_alloc_slow_call(&mut self, extra_args: &[Value]) -> Value {
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        let fn_ptr = self.load_t(
            self.ptr_ty,
            table,
            jcx_offset(RuntimeFn::AllocSlow.table_byte_offset()),
        );
        let sig_ref = self.runtime_call_sig(extra_args.len());
        let mut call_args = Vec::with_capacity(extra_args.len() + 1);
        call_args.push(self.jcx);
        call_args.extend_from_slice(extra_args);
        let call = self.b.ins().call_indirect(sig_ref, fn_ptr, &call_args);
        self.meta.call_frame_states.push(None);
        self.b.inst_results(call)[0]
    }

    pub(super) fn emit_runtime_call_raw(
        &mut self,
        rt_fn: RuntimeFn,
        extra_args: &[Value],
        fs: FsId,
    ) -> ValRes {
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        let fn_ptr = self.load_t(self.ptr_ty, table, jcx_offset(rt_fn.table_byte_offset()));
        let sig_ref = self.runtime_call_sig(extra_args.len());
        let mut call_args = Vec::with_capacity(extra_args.len() + 1);
        call_args.push(self.jcx);
        call_args.extend_from_slice(extra_args);

        let call = self.b.ins().call_indirect(sig_ref, fn_ptr, &call_args);
        let ret = self.b.inst_results(call)[0];
        self.meta.call_frame_states.push(Some(fs));

        self.emit_exception_check(fs)?;
        let after_ret = self.func.frame_states[fs]
            .after_call
            .is_some()
            .then_some(ret);
        self.emit_invalidation_check_with_ret(fs, after_ret)?;
        Ok(ret)
    }

    pub(super) fn lower_store_field_rc(
        &mut self,
        obj: ValueId,
        off: u32,
        val: ValueId,
    ) -> Result<Option<Value>, LowerError> {
        let obj_v = self.clif_val(obj)?;
        let val_v = self.clif_val(val)?;
        self.emit_store_field_rc_raw(obj_v, off, val_v)?;
        Ok(None)
    }

    fn emit_store_field_rc_raw(
        &mut self,
        obj_v: Value,
        off: u32,
        val_v: Value,
    ) -> Result<(), LowerError> {
        #[allow(clippy::cast_possible_truncation)]
        let base = boa_jit_abi::INOBJECT_SLOTS_OFFSET as u32;
        let slot_idx = off
            .checked_sub(base)
            .filter(|d| d.is_multiple_of(8))
            .and_then(|d| i32::try_from(d / 8).ok())
            .ok_or_else(|| {
                LowerError::Cranelift(format!("StoreFieldRc invalid in-object offset {off}"))
            })?;
        let slot_raw = self.iconst64(RawValue::from_i32(slot_idx).to_bits());
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        let fn_ptr = self.load_t(
            self.ptr_ty,
            table,
            jcx_offset(RuntimeFn::SetNamedGeneric.table_byte_offset()),
        );
        let sig_ref = self.runtime_call_sig(3);
        let _ = self
            .b
            .ins()
            .call_indirect(sig_ref, fn_ptr, &[self.jcx, obj_v, slot_raw, val_v]);
        self.meta.call_frame_states.push(None);
        Ok(())
    }

    /// Lowers a single-op RC-checked fixed in-object store: keeps the hot path linear and puts
    /// the rare external-RC `SetNamedGeneric` fallback in a cold out-of-line block.
    pub(super) fn lower_store_field_checked(
        &mut self,
        obj: ValueId,
        off: u32,
        val: ValueId,
        wb: bool,
        check_val: bool,
    ) -> Result<Option<Value>, LowerError> {
        let obj_v = self.clif_val(obj)?;
        let val_v = self.clif_val(val)?;
        let ptr = self.untag_pointer(obj_v);
        let disp = i32::try_from(off).map_err(|_| {
            LowerError::Cranelift(format!("StoreFieldChecked offset overflow {off}"))
        })?;
        let old_v = self.load_t(I64, ptr, disp);
        let old_top = self.b.ins().ushr_imm_s(old_v, 48);
        let old_diff = self.b.ins().iadd_imm_s(old_top, -0x7FFD);
        let mut ok = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThan, old_diff, 2);
        if check_val {
            let val_top = self.b.ins().ushr_imm_s(val_v, 48);
            let val_diff = self.b.ins().iadd_imm_s(val_top, -0x7FFD);
            let val_ok = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThan, val_diff, 2);
            ok = self.b.ins().band(ok, val_ok);
        }
        let fast_bb = self.b.create_block();
        let slow_bb = self.cold_block();
        let done_bb = self.b.create_block();
        self.b.ins().brif(ok, fast_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(fast_bb);
        self.store_t(val_v, ptr, disp);
        if wb {
            let val_known_gc = self.func.values[val].ty == crate::ir::TypeSet::OBJECT;
            self.emit_write_barrier(obj_v, val_v, val_known_gc);
        }
        self.b.ins().jump(done_bb, &[]);

        self.b.switch_to_block(slow_bb);
        self.emit_store_field_rc_raw(obj_v, off, val_v)?;
        self.b.ins().jump(done_bb, &[]);

        self.b.switch_to_block(done_bb);
        Ok(None)
    }

    pub(super) fn emit_write_barrier(&mut self, owner: Value, value: Value, val_known_gc: bool) {
        if self.inline_immix_wb {
            self.emit_write_barrier_compact(owner, value, val_known_gc);
            return;
        }
        let cont_bb = self.b.create_block();
        let chk_bb = if val_known_gc {
            None
        } else {
            let is_gc = self.is_gc_cell_tag(value);
            let bb = self.b.create_block();
            self.b.ins().brif(is_gc, bb, &[], cont_bb, &[]);
            Some(bb)
        };
        let (no_mask_bb, side_bb, bmp_bb, val_chk_bb, val_bmp_bb, wb_bb, inv_bb, call_bb) = (
            self.cold_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.cold_block(),
            self.cold_block(),
            self.cold_block(),
        );

        // Fast inline Immix bitmap filter when `block_mask` is configured (all live engine runs);
        // unit tests without real Immix blocks leave `block_mask == 0` and check `side_table_base`.
        if let Some(bb) = chk_bb {
            self.b.switch_to_block(bb);
        }
        let block_mask = self.load_jcx_ptr(jit_context_offsets::BLOCK_MASK);
        self.br_nz(block_mask, side_bb, no_mask_bb);

        self.b.switch_to_block(no_mask_bb);
        let side_table = self.load_jcx_ptr(jit_context_offsets::SIDE_TABLE_BASE);
        self.br_nz(side_table, wb_bb, cont_bb);

        self.b.switch_to_block(side_bb);
        let owner_ptr = self.untag_pointer(owner);
        let hdr = self.load_t(I64, owner_ptr, 0);
        let special = self.b.ins().band_imm_s(hdr, WB_SPECIAL_MASK);
        self.br_nz(special, wb_bb, bmp_bb);

        self.b.switch_to_block(bmp_bb);
        let block_base = self.b.ins().band(owner_ptr, block_mask);
        let side_ptr = self.load_t(
            self.ptr_ty,
            block_base,
            jcx_offset(IMMIX_SIDE_TABLE_PTR_OFFSET),
        );
        let off = self.b.ins().band_imm_s(owner_ptr, BLOCK_OFF_MASK);
        let word_idx = self.b.ins().ushr_imm_s(off, 9);
        let word_byte = self.b.ins().ishl_imm_s(word_idx, 3);
        let bit_idx = self.b.ins().ushr_imm_s(off, 3);
        let bit_shift = self.b.ins().band_imm_s(bit_idx, 63);
        let word_base = self.b.ins().iadd(side_ptr, word_byte);
        let mark_word = self.load_t(I64, word_base, jcx_offset(IMMIX_MARK_BITMAP_OFFSET));
        let log_word = self.load_t(I64, word_base, jcx_offset(IMMIX_LOGGED_BITMAP_OFFSET));
        let unlogged_old = self.b.ins().band_not(mark_word, log_word);
        let shifted = self.b.ins().ushr(unlogged_old, bit_shift);
        let need_wb = self.b.ins().band_imm_s(shifted, 1);
        self.br_nz(need_wb, val_chk_bb, cont_bb);

        // Filter `old -> old` edges inline so writes of already-marked Immix targets never spill
        // registers or enter C-ABI `rt_t2_write_barrier` (which leaves `owner` unlogged).
        self.b.switch_to_block(val_chk_bb);
        let val_ptr = self.untag_pointer(value);
        let val_hdr = self.load_t(I64, val_ptr, 0);
        let val_special = self.b.ins().band_imm_s(val_hdr, WB_SPECIAL_MASK);
        self.br_nz(val_special, wb_bb, val_bmp_bb);

        self.b.switch_to_block(val_bmp_bb);
        let val_block = self.b.ins().band(val_ptr, block_mask);
        let val_side = self.load_t(
            self.ptr_ty,
            val_block,
            jcx_offset(IMMIX_SIDE_TABLE_PTR_OFFSET),
        );
        let val_off = self.b.ins().band_imm_s(val_ptr, BLOCK_OFF_MASK);
        let val_word_idx = self.b.ins().ushr_imm_s(val_off, 9);
        let val_word_byte = self.b.ins().ishl_imm_s(val_word_idx, 3);
        let val_bit_idx = self.b.ins().ushr_imm_s(val_off, 3);
        let val_bit_shift = self.b.ins().band_imm_s(val_bit_idx, 63);
        let val_word_base = self.b.ins().iadd(val_side, val_word_byte);
        let val_mark_word = self.load_t(I64, val_word_base, jcx_offset(IMMIX_MARK_BITMAP_OFFSET));
        let val_shifted = self.b.ins().ushr(val_mark_word, val_bit_shift);
        let val_marked = self.b.ins().band_imm_s(val_shifted, 1);
        self.br_nz(val_marked, cont_bb, wb_bb);

        self.b.switch_to_block(wb_bb);
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        self.br_nz(table, inv_bb, cont_bb);

        self.b.switch_to_block(inv_bb);
        let fn_ptr = self.load_t(
            self.ptr_ty,
            table,
            jcx_offset(RuntimeFn::WriteBarrier.table_byte_offset()),
        );
        self.br_nz(fn_ptr, call_bb, cont_bb);

        self.b.switch_to_block(call_bb);
        let sig = self.write_barrier_sig();
        self.b
            .ins()
            .call_indirect(sig, fn_ptr, &[self.jcx, owner, value]);
        self.meta.call_frame_states.push(None);
        self.b.ins().jump(cont_bb, &[]);
        self.b.switch_to_block(cont_bb);
    }

    /// Compact inline Immix write barrier for live engine execution: constant `IMMIX_BLOCK_MASK`,
    /// optional tag-check elision when `val_known_gc`, and a single out-of-line cold call block.
    fn emit_write_barrier_compact(&mut self, owner: Value, value: Value, val_known_gc: bool) {
        let (bmp_bb, val_chk_bb, val_bmp_bb, cold_bb, cont_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.cold_block(),
            self.b.create_block(),
        );
        if !val_known_gc {
            let side_bb = self.b.create_block();
            let is_gc = self.is_gc_cell_tag(value);
            self.b.ins().brif(is_gc, side_bb, &[], cont_bb, &[]);
            self.b.switch_to_block(side_bb);
        }
        let owner_ptr = self.untag_pointer(owner);
        let hdr = self.load_t(I64, owner_ptr, 0);
        let special = self.b.ins().band_imm_s(hdr, WB_SPECIAL_MASK);
        self.br_nz(special, cold_bb, bmp_bb);

        self.b.switch_to_block(bmp_bb);
        let block_base = self.b.ins().band_imm_s(owner_ptr, !BLOCK_OFF_MASK);
        let side_ptr = self.load_t(
            self.ptr_ty,
            block_base,
            jcx_offset(IMMIX_SIDE_TABLE_PTR_OFFSET),
        );
        let off = self.b.ins().band_imm_s(owner_ptr, BLOCK_OFF_MASK);
        let word_byte = self.b.ins().ushr_imm_s(off, 6);
        let word_byte = self.b.ins().band_imm_s(word_byte, !7);
        let bit_shift = self.b.ins().ushr_imm_s(off, 3);
        let word_base = self.b.ins().iadd(side_ptr, word_byte);
        let mark_word = self.load_t(I64, word_base, jcx_offset(IMMIX_MARK_BITMAP_OFFSET));
        let log_word = self.load_t(I64, word_base, jcx_offset(IMMIX_LOGGED_BITMAP_OFFSET));
        let unlogged_old = self.b.ins().band_not(mark_word, log_word);
        let shifted = self.b.ins().ushr(unlogged_old, bit_shift);
        let need_wb = self.b.ins().band_imm_s(shifted, 1);
        self.br_nz(need_wb, val_chk_bb, cont_bb);

        // Filter `old -> old` edges inline so stores of already-marked Immix targets avoid
        // repeated `cold_bb` C-ABI `rt_t2_write_barrier` calls on unlogged old owners.
        self.b.switch_to_block(val_chk_bb);
        let val_ptr = self.untag_pointer(value);
        let val_hdr = self.load_t(I64, val_ptr, 0);
        let val_special = self.b.ins().band_imm_s(val_hdr, WB_SPECIAL_MASK);
        self.br_nz(val_special, cold_bb, val_bmp_bb);

        self.b.switch_to_block(val_bmp_bb);
        let val_block = self.b.ins().band_imm_s(val_ptr, !BLOCK_OFF_MASK);
        let val_side = self.load_t(
            self.ptr_ty,
            val_block,
            jcx_offset(IMMIX_SIDE_TABLE_PTR_OFFSET),
        );
        let val_off = self.b.ins().band_imm_s(val_ptr, BLOCK_OFF_MASK);
        let val_word_byte = self.b.ins().ushr_imm_s(val_off, 6);
        let val_word_byte = self.b.ins().band_imm_s(val_word_byte, !7);
        let val_bit_shift = self.b.ins().ushr_imm_s(val_off, 3);
        let val_word_base = self.b.ins().iadd(val_side, val_word_byte);
        let val_mark_word = self.load_t(I64, val_word_base, jcx_offset(IMMIX_MARK_BITMAP_OFFSET));
        let val_shifted = self.b.ins().ushr(val_mark_word, val_bit_shift);
        let val_marked = self.b.ins().band_imm_s(val_shifted, 1);
        self.br_nz(val_marked, cont_bb, cold_bb);

        self.b.switch_to_block(cold_bb);
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        let fn_ptr = self.load_t(
            self.ptr_ty,
            table,
            jcx_offset(RuntimeFn::WriteBarrier.table_byte_offset()),
        );
        let sig = self.write_barrier_sig();
        self.b
            .ins()
            .call_indirect(sig, fn_ptr, &[self.jcx, owner, value]);
        self.meta.call_frame_states.push(None);
        self.b.ins().jump(cont_bb, &[]);
        self.b.switch_to_block(cont_bb);
    }

    pub(super) fn emit_exception_check(&mut self, fs: FsId) -> Result<(), LowerError> {
        let flag = self.load_t(
            I8,
            self.jcx,
            jcx_offset(jit_context_offsets::PENDING_EXCEPTION),
        );
        let exc_bb = if self.func.try_exc_pc(fs).is_some() {
            self.register_deopt(fs, DeoptReason::GuardFail)?
        } else {
            self.exception_exit_block()
        };
        let cont_bb = self.b.create_block();
        self.br_nz(flag, exc_bb, cont_bb);
        self.b.switch_to_block(cont_bb);
        Ok(())
    }

    pub(super) fn emit_invalidation_check(&mut self, fs: FsId) -> Result<(), LowerError> {
        self.emit_invalidation_check_with_ret(fs, None)
    }

    fn emit_invalidation_check_with_ret(
        &mut self,
        fs: FsId,
        call_ret: Option<Value>,
    ) -> Result<(), LowerError> {
        let inv_ptr = self.load_jcx_ptr(jit_context_offsets::CODE_INVALIDATED);
        let (check_bb, cont_bb) = (self.b.create_block(), self.b.create_block());
        self.br_nz(inv_ptr, check_bb, cont_bb);

        self.b.switch_to_block(check_bb);
        let flag = self.load_t(I8, inv_ptr, 0);
        let deopt_bb = self.register_deopt_with_ret(fs, DeoptReason::Invalidated, call_ret)?;
        self.br_nz(flag, deopt_bb, cont_bb);
        self.b.switch_to_block(cont_bb);
        Ok(())
    }

    pub(super) fn runtime_call_sig(&mut self, extra_argc: usize) -> SigRef {
        if let Some(&sig) = self.sigs.rt.get(&extra_argc) {
            return sig;
        }
        let mut params = Vec::with_capacity(extra_argc + 1);
        params.push(self.ptr_ty);
        params.resize(extra_argc + 1, I64);
        let sig_ref = self.import_sig(&params, Some(I64));
        self.sigs.rt.insert(extra_argc, sig_ref);
        sig_ref
    }

    fn write_barrier_sig(&mut self) -> SigRef {
        if let Some(sig) = self.sigs.wb {
            return sig;
        }
        let sig_ref = self.import_sig(&[self.ptr_ty, I64, I64], None);
        self.sigs.wb = Some(sig_ref);
        sig_ref
    }

    fn self_call_sig(&mut self) -> SigRef {
        if let Some(sig) = self.sigs.self_call {
            return sig;
        }
        let sig_ref = self.import_sig(&[self.ptr_ty, self.ptr_ty, self.ptr_ty], Some(I32));
        self.sigs.self_call = Some(sig_ref);
        sig_ref
    }
}

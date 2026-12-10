//! Lowering of runtime, JS, and native calls, write-barrier slow paths, and post-call checks.

use boa_jit_abi::{
    FORWARDING_BIT, IMMIX_BLOCK_SIZE, IMMIX_LOGGED_BITMAP_OFFSET, IMMIX_MARK_BITMAP_OFFSET,
    IMMIX_PREFIX_SLAB_BIT, IMMIX_SIDE_TABLE_PTR_OFFSET, MAX_T2_SELF_RECURSION, RuntimeFn, Status,
    jit_context_offsets,
};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I8, I32, I64};
use cranelift_codegen::ir::{
    InstBuilder, MemFlagsData, SigRef, StackSlotData, StackSlotKind, Value,
};

use crate::index::{BuiltinId, FsId, ValueId};
use crate::ir::{CallTarget, DeoptReason};

use super::{EntryMode, LowerError, Lowerer, ValRes, jcx_offset};

const WB_SPECIAL_MASK: i64 = 0x3;
const BLOCK_OFF_MASK: i64 = 0x7FFF;
const _: () = {
    assert!((FORWARDING_BIT | IMMIX_PREFIX_SLAB_BIT) == 0x3);
    assert!(IMMIX_BLOCK_SIZE - 1 == 0x7FFF);
};

impl Lowerer<'_, '_> {
    pub(super) fn emit_requests_poll(&mut self) {
        let req_ptr = self.load_jcx_ptr(jit_context_offsets::REQUESTS_FLAGS_PTR);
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

    pub(super) fn lower_call_runtime(
        &mut self,
        rt_fn: RuntimeFn,
        args: &[ValueId],
        fs: FsId,
    ) -> ValRes {
        if rt_fn == RuntimeFn::ConstructGeneric {
            let (&ctor_vid, rest) = args.split_first().ok_or_else(|| {
                LowerError::Cranelift("ConstructGeneric requires constructor operand".to_owned())
            })?;
            let ctor = self.clif_val(ctor_vid)?;
            return self.emit_generic_construct(ctor, rest, fs);
        }
        if matches!(
            rt_fn,
            RuntimeFn::ConcatSlice | RuntimeFn::AddChain | RuntimeFn::StringAppendChain
        ) {
            let (args_ptr, arg_len) = self.pack_stack_args(args, "ConcatSlice")?;
            return self.emit_runtime_call_raw(rt_fn, &[args_ptr, arg_len], fs);
        }
        let raw_args: Vec<Value> = args
            .iter()
            .map(|&a| self.clif_val(a))
            .collect::<Result<_, _>>()?;
        self.emit_runtime_call_raw(rt_fn, &raw_args, fs)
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
        let slot_raw = self.iconst64(boa_jit_abi::RawValue::from_i32(slot_idx).to_bits());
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
        let (no_mask_bb, side_bb, bmp_bb, wb_bb, inv_bb, call_bb) = (
            self.cold_block(),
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
        self.br_nz(need_wb, wb_bb, cont_bb);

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
        let (bmp_bb, cold_bb, cont_bb) = (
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
        self.br_nz(need_wb, cold_bb, cont_bb);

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

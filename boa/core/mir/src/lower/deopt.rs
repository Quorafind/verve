//! Cold deoptimization exit registration and emission.

use boa_jit_abi::{RuntimeFn, Status, jit_context_offsets};
use cranelift_codegen::ir::types::{I32, I64};
use cranelift_codegen::ir::{Block, BlockArg, InstBuilder, MemFlagsData, SigRef, Value};

use crate::index::{AllocId, FsId, ValueId};
use crate::ir::{DeoptReason, FsValue, Func, Repr};

use super::{DeoptLayout, EntryMode, LowerError, Lowerer, PendingDeopt, ValRes, jcx_offset};

impl Lowerer<'_, '_> {
    pub(super) fn register_deopt(
        &mut self,
        fs: FsId,
        reason: DeoptReason,
    ) -> Result<Block, LowerError> {
        self.register_deopt_with_ret(fs, reason, None)
    }

    pub(super) fn register_deopt_with_ret(
        &mut self,
        fs: FsId,
        reason: DeoptReason,
        call_ret: Option<Value>,
    ) -> Result<Block, LowerError> {
        if let EntryMode::FastReg {
            ref mut deopt_hole_bb,
            ..
        } = self.mode
        {
            if let Some(bb) = *deopt_hole_bb {
                return Ok(bb);
            }
            let bb = self.b.create_block();
            self.b.set_cold_block(bb);
            if let EntryMode::FastReg {
                ref mut deopt_hole_bb,
                ..
            } = self.mode
            {
                *deopt_hole_bb = Some(bb);
            }
            return Ok(bb);
        }
        if call_ret.is_none()
            && let Some(&existing) = self.deopt_dedup.get(&(fs, reason))
        {
            return Ok(existing);
        }
        let live_values = collect_live_values(self.func, fs)?;
        let value_reprs = live_values
            .iter()
            .map(|&v| self.func.values[v].repr)
            .collect();
        let deopt_id = u32::try_from(self.meta.deopt_layouts.len())
            .map_err(|_| LowerError::Cranelift("deopt exit count exceeds u32::MAX".to_owned()))?;
        let block = self.cold_block();
        self.meta.deopt_layouts.push(DeoptLayout {
            deopt_id,
            fs,
            reason,
            value_reprs,
        });
        self.meta.deopt_table.push((deopt_id, fs, reason));
        if call_ret.is_none() {
            self.deopt_dedup.insert((fs, reason), block);
        }
        self.pending_deopts.push(PendingDeopt {
            block,
            deopt_id,
            live_values,
            call_ret,
        });
        Ok(block)
    }

    pub(super) fn emit_pending_deopts(&mut self) -> Result<(), LowerError> {
        let exits = std::mem::take(&mut self.pending_deopts);
        if exits.is_empty() {
            return Ok(());
        }
        // Share a single cold callback+return tail across all deopt exits in the function so
        // Cranelift regalloc/CFG does not duplicate 3 blocks per guard.
        let tail_bb = self.cold_block();
        self.b.append_block_param(tail_bb, I32);
        for exit in &exits {
            self.emit_deopt_exit(exit, tail_bb)?;
        }
        self.emit_shared_deopt_tail(tail_bb);
        Ok(())
    }

    fn emit_deopt_exit(&mut self, exit: &PendingDeopt, tail_bb: Block) -> Result<(), LowerError> {
        self.b.switch_to_block(exit.block);
        let id_arg = self.b.ins().iconst(I32, i64::from(exit.deopt_id));
        if !exit.live_values.is_empty() || exit.call_ret.is_some() {
            let buf = self.load_jcx_ptr(jit_context_offsets::DEOPT_BUF);
            if !self.inline_immix_wb {
                let spill_bb = self.cold_block();
                self.b
                    .ins()
                    .brif(buf, spill_bb, &[], tail_bb, &[BlockArg::Value(id_arg)]);
                self.b.switch_to_block(spill_bb);
            }
            for (slot, &vid) in exit.live_values.iter().enumerate() {
                let encoded = self.encode_deopt_value(vid)?;
                let off = slot
                    .checked_mul(8)
                    .and_then(|b| i32::try_from(b).ok())
                    .ok_or_else(|| LowerError::Cranelift("deopt_buf offset overflow".to_owned()))?;
                self.store_t(encoded, buf, off);
            }
            if let Some(ret_val) = exit.call_ret {
                let off = exit
                    .live_values
                    .len()
                    .checked_mul(8)
                    .and_then(|b| i32::try_from(b).ok())
                    .ok_or_else(|| LowerError::Cranelift("deopt_buf offset overflow".to_owned()))?;
                self.store_t(ret_val, buf, off);
            }
        }
        self.b.ins().jump(tail_bb, &[BlockArg::Value(id_arg)]);
        Ok(())
    }

    fn emit_shared_deopt_tail(&mut self, tail_bb: Block) {
        self.b.switch_to_block(tail_bb);
        let id_arg = self.b.block_params(tail_bb)[0];
        let table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        let (load_bb, call_bb, ret_bb) = (self.cold_block(), self.cold_block(), self.cold_block());
        self.br_nz(table, load_bb, ret_bb);

        self.b.switch_to_block(load_bb);
        let off = jcx_offset(RuntimeFn::Deoptimize.table_byte_offset());
        let fn_ptr = self.load_t(self.ptr_ty, table, off);
        self.br_nz(fn_ptr, call_bb, ret_bb);

        self.b.switch_to_block(call_bb);
        let sig = self.deopt_callback_sig();
        self.b.ins().call_indirect(sig, fn_ptr, &[self.jcx, id_arg]);
        self.b.ins().jump(ret_bb, &[]);

        self.b.switch_to_block(ret_bb);
        self.ret_status(Status::Deopt);
    }

    fn encode_deopt_value(&mut self, vid: ValueId) -> ValRes {
        let v = self.clif_val(vid)?;
        Ok(match self.func.values[vid].repr {
            Repr::Tagged | Repr::Word => v,
            Repr::Int32 => self.b.ins().sextend(I64, v),
            Repr::Float64 => self.b.ins().bitcast(I64, MemFlagsData::new(), v),
            Repr::Bool => self.b.ins().uextend(I64, v),
        })
    }

    fn deopt_callback_sig(&mut self) -> SigRef {
        if let Some(sig) = self.sigs.deopt {
            return sig;
        }
        let sig_ref = self.import_sig(&[self.ptr_ty, I32], None);
        self.sigs.deopt = Some(sig_ref);
        sig_ref
    }
}

pub(super) fn collect_live_values(func: &Func, root: FsId) -> Result<Vec<ValueId>, LowerError> {
    let (mut out, mut seen_fs, mut seen_alloc) = (Vec::new(), Vec::new(), Vec::new());
    let mut cur = Some(root);
    while let Some(fs_id) = cur.filter(|id| !seen_fs.contains(id)) {
        let state = func
            .frame_states
            .get(fs_id)
            .ok_or_else(|| LowerError::Cranelift(format!("invalid frame state {fs_id}")))?;
        seen_fs.push(fs_id);
        let mut direct = Vec::new();
        state.visit_values(|fv| direct.push(fv));
        for fv in direct {
            collect_fs_value(func, fv, &mut seen_alloc, &mut out)?;
        }
        cur = state.outer;
    }
    Ok(out)
}

fn collect_fs_value(
    func: &Func,
    fv: FsValue,
    seen_alloc: &mut Vec<AllocId>,
    out: &mut Vec<ValueId>,
) -> Result<(), LowerError> {
    match fv {
        FsValue::Value(vid) => {
            if func.values.get(vid).is_none() {
                return Err(LowerError::Cranelift(format!("invalid fs value {vid}")));
            }
            out.push(vid);
        }
        FsValue::Materialize(aid) if !seen_alloc.contains(&aid) => {
            let obj = func
                .allocations
                .get(aid)
                .ok_or_else(|| LowerError::Cranelift(format!("invalid allocation {aid}")))?;
            seen_alloc.push(aid);
            if let Some(ex) = obj.existing {
                collect_fs_value(func, ex, seen_alloc, out)?;
            }
            for &field in &obj.fields {
                collect_fs_value(func, field, seen_alloc, out)?;
            }
        }
        FsValue::Materialize(_)
        | FsValue::Const(_)
        | FsValue::Undefined
        | FsValue::OptimizedOut => {}
    }
    Ok(())
}

//! Conservative bytecode pattern recognition and T2 MIR lowering for standard synchronous
//! `for (const x of arr)` loops over dense `Array`s.
//!
//! Recognizes the exact exception-closing handler pairs emitted by
//! `ByteCompiler::compile_for_of_loop`, verifies that *every* `CodeBlock::handlers` entry belongs
//! to a verified `for-of` loop (rejecting user `try/catch/finally` handlers), and lowers the
//! iteration directly onto virtual `(arr, idx)` SSA state slots with exact deoptimization
//! restoration into `CallFrame::iterators`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{ELEMENTS_CAPACITY_OFFSET, OBJECT_ELEMENTS_OFFSET};
use boa_mir::{
    ConstVal, DeoptReason, FieldKind, IntCmp, IntrinsicOp, OnOverflow, Op, ProtectorId, Repr,
    Terminator, TypeSet,
};
use rustc_hash::FxHashMap;

use crate::object::protectors::ProtectorKind;
use crate::vm::code_block::Handler;
use crate::vm::opcode::{Instruction, RegisterOperand};

use super::graph::{BuildFailure, DecodedInst, GraphCtx};
use super::snapshot::u32_off;

/// Maximum number of verified `for-of` loops per T2-compiled function (bounds hidden state slots).
const MAX_FOR_OF_LOOPS: usize = 4;

/// Verified bytecode layout of a single synchronous `for (const x of expr)` loop.
#[derive(Debug, Clone, Copy)]
pub(super) struct ForOfLoopSpec {
    /// Zero-based index into `ForOfPlan::loops` (ascending by `get_iter_pc`).
    pub(super) id: usize,
    /// PC of `Instruction::IteratorNext` (loop header).
    pub(super) loop_pc: u32,
    /// PC of `Instruction::IteratorValue { dst }` (first block inside the loop body).
    pub(super) iter_val_pc: u32,
    /// Target register written by `IteratorValue`.
    pub(super) val_reg: RegisterOperand,
    /// PC of the cold exception-close `catch` block (`h1.end`).
    pub(super) catch_pc: u32,
    /// PC of `Instruction::JumpLoop { address: loop_pc }`.
    pub(super) continue_pc: u32,
    /// PC immediately following the normal-exit `iterator_close(false)` sequence.
    pub(super) after_exit_pc: u32,
}

/// Verified per-function `for-of` loop lowering plan.
#[derive(Debug, Clone, Default)]
pub(super) struct ForOfPlan {
    pub(super) loops: Vec<ForOfLoopSpec>,
    pub(super) by_get_iter: FxHashMap<u32, usize>,
    pub(super) by_loop_pc: FxHashMap<u32, usize>,
    pub(super) by_iter_val: FxHashMap<u32, usize>,
}

impl ForOfPlan {
    /// Number of extra virtual `(arr, idx)` state slots appended after `reg_count + 1`.
    #[inline]
    pub(super) const fn extra_slots(&self) -> usize {
        self.loops.len() * 2
    }

    /// Returns `true` when `loop_id`'s virtual iterator is logically on `frame.iterators` at `pc`.
    #[inline]
    pub(super) fn is_active_at(&self, loop_id: usize, pc: u32) -> bool {
        let Some(spec) = self.loops.get(loop_id) else {
            return false;
        };
        pc >= spec.loop_pc && pc <= spec.continue_pc
    }

    /// Returns `true` when `pc` is any of the verified `for-of` header/body-entry opcodes.
    #[inline]
    pub(super) fn is_managed_pc(&self, pc: u32) -> bool {
        self.by_get_iter.contains_key(&pc)
            || self.by_loop_pc.contains_key(&pc)
            || self.by_iter_val.contains_key(&pc)
    }
}

/// Checks whether `decoded[start..]` matches the exact 5-instruction synchronous `iterator_close`
/// sequence emitted by `ByteCompiler::iterator_close(false)` and returns its end PC.
fn match_sync_iterator_close(decoded: &[DecodedInst], start: usize) -> Option<(usize, u32)> {
    let slice = decoded.get(start..start + 5)?;
    let Instruction::IteratorReturn { value, called } = slice[0].instr else {
        return None;
    };
    let Instruction::JumpIfFalse {
        address: end_a,
        value: jf_val,
    } = slice[1].instr
    else {
        return None;
    };
    if usize::from(jf_val) != usize::from(called) {
        return None;
    }
    let Instruction::IsObject { value: io_val } = slice[2].instr else {
        return None;
    };
    if usize::from(io_val) != usize::from(value) {
        return None;
    }
    let Instruction::JumpIfTrue {
        address: end_b,
        value: true_val,
    } = slice[3].instr
    else {
        return None;
    };
    if usize::from(true_val) != usize::from(value) {
        return None;
    }
    if !matches!(slice[4].instr, Instruction::ThrowNewTypeError { .. }) {
        return None;
    }
    let end_pc = slice[4].next_pc;
    if u32::from(end_a) != end_pc || u32::from(end_b) != end_pc {
        return None;
    }
    Some((start + 5, end_pc))
}

/// Validates that `handlers` consists exclusively of standard synchronous `for-of` exception-close
/// pairs (`ByteCompiler::compile_for_of_loop`) with no early `break`/`return` iterator closes
/// inside loop bodies. Returns `Some(empty)` when `handlers` is empty, or `None` to reject T2.
pub(super) fn analyze_for_of_handlers(
    decoded: &[DecodedInst],
    handlers: &[Handler],
) -> Option<ForOfPlan> {
    if handlers.is_empty() {
        return Some(ForOfPlan::default());
    }
    if handlers.len() > MAX_FOR_OF_LOOPS * 2 || !handlers.len().is_multiple_of(2) {
        return None;
    }

    let pc_to_idx: FxHashMap<u32, usize> =
        decoded.iter().enumerate().map(|(i, d)| (d.pc, i)).collect();
    let mut claimed = vec![false; handlers.len()];
    let mut plan = ForOfPlan::default();

    for (i, item) in decoded.iter().enumerate() {
        let Instruction::GetIterator { .. } = item.instr else {
            continue;
        };
        if plan.loops.len() >= MAX_FOR_OF_LOOPS {
            return None;
        }
        let header = decoded.get(i + 1..i + 5)?;
        if !matches!(header[0].instr, Instruction::IteratorNext) {
            return None;
        }
        let Instruction::IteratorDone { dst: done_reg } = header[1].instr else {
            return None;
        };
        let Instruction::JumpIfTrue {
            address: exit_addr,
            value: jt_val,
        } = header[2].instr
        else {
            return None;
        };
        if usize::from(jt_val) != usize::from(done_reg) {
            return None;
        }
        let Instruction::IteratorValue { dst: val_reg } = header[3].instr else {
            return None;
        };
        let loop_pc = header[0].pc;
        let iter_val_pc = header[3].pc;
        let body_start_pc = header[3].next_pc;
        let exit_pc = u32::from(exit_addr);

        // Claim outer body handler `h1`: starts immediately after `IteratorValue`.
        let h1_idx = handlers.iter().enumerate().position(|(hi, h)| {
            !claimed[hi] && u32::from(h.start) == body_start_pc && u32::from(h.end) > body_start_pc
        })?;
        let h1 = handlers[h1_idx];
        let catch_pc = u32::from(h1.end);
        let catch_idx = *pc_to_idx.get(&catch_pc)?;
        if catch_idx == 0 {
            return None;
        }

        // Body must end with `Jump { address: continue_pc }` skipping the cold catch block.
        let Instruction::Jump { address: cont_addr } = decoded[catch_idx - 1].instr else {
            return None;
        };
        let continue_pc = u32::from(cont_addr);

        // Cold catch block: `Exception(err); [h2: iterator_close(false)]; Throw(err)`.
        let Instruction::Exception { dst: err_reg } = decoded[catch_idx].instr else {
            return None;
        };
        let close_start_pc = decoded.get(catch_idx + 1)?.pc;
        let (after_close_idx, throw_pc) = match_sync_iterator_close(decoded, catch_idx + 1)?;
        let h2_idx = handlers.iter().enumerate().position(|(hi, h)| {
            hi != h1_idx
                && !claimed[hi]
                && u32::from(h.start) == close_start_pc
                && u32::from(h.end) == throw_pc
                && h.environment_count == h1.environment_count
        })?;
        let Instruction::Throw { src: throw_src } = decoded.get(after_close_idx)?.instr else {
            return None;
        };
        if usize::from(throw_src) != usize::from(err_reg) {
            return None;
        }

        // `continue_pc` must be `JumpLoop { address: loop_pc }`.
        let cont_idx = *pc_to_idx.get(&continue_pc)?;
        let Instruction::JumpLoop { address: back_addr } = decoded[cont_idx].instr else {
            return None;
        };
        if u32::from(back_addr) != loop_pc {
            return None;
        }

        // Normal exit at `exit_pc` must be `iterator_close(false)`.
        let exit_idx = *pc_to_idx.get(&exit_pc)?;
        let (_, after_exit_pc) = match_sync_iterator_close(decoded, exit_idx)?;

        // Conservatively forbid early `IteratorReturn` / `IteratorPop` / `Return` inside the body
        // (nested `for-of` loops are allowed since their own `IteratorReturn` lives inside their
        // own catch/exit blocks, verified recursively on their iteration).
        let body_start_idx = *pc_to_idx.get(&body_start_pc)?;
        if decoded[body_start_idx..catch_idx - 1].iter().any(|d| {
            matches!(
                d.instr,
                Instruction::Return
                    | Instruction::IteratorPop { .. }
                    | Instruction::GetAsyncIterator { .. }
                    | Instruction::CreateForInIterator { .. }
            )
        }) {
            return None;
        }

        claimed[h1_idx] = true;
        claimed[h2_idx] = true;
        let id = plan.loops.len();
        plan.by_get_iter.insert(item.pc, id);
        plan.by_loop_pc.insert(loop_pc, id);
        plan.by_iter_val.insert(iter_val_pc, id);
        plan.loops.push(ForOfLoopSpec {
            id,
            loop_pc,
            iter_val_pc,
            val_reg,
            catch_pc,
            continue_pc,
            after_exit_pc,
        });
    }

    if !claimed.iter().all(|&c| c) || plan.loops.is_empty() {
        return None;
    }

    // Verify no unmanaged `IteratorReturn` appears inside any loop body outside claimed blocks.
    let mut managed_close_ranges: Vec<(u32, u32)> = Vec::with_capacity(plan.loops.len() * 2);
    for spec in &plan.loops {
        managed_close_ranges.push((spec.catch_pc, spec.continue_pc));
        managed_close_ranges.push((spec.continue_pc, spec.after_exit_pc));
    }
    for item in decoded {
        if matches!(item.instr, Instruction::IteratorReturn { .. })
            && !managed_close_ranges
                .iter()
                .any(|&(s, e)| item.pc >= s && item.pc < e)
        {
            return None;
        }
    }

    Some(plan)
}

impl GraphCtx {
    /// Emits T2 guards and virtual slot initialization for `Instruction::GetIterator { src }`
    /// matching a verified `ForOfLoopSpec`.
    pub(super) fn emit_for_of_get_iterator(
        &mut self,
        src: RegisterOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let Some(&loop_id) = self.for_of.by_get_iter.get(&pc) else {
            return Err(BuildFailure::Unsupported);
        };
        if self.snap.array_shapes.is_empty() {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        self.b.emit_void(
            Op::GuardProtector(ProtectorId::new(ProtectorKind::ArrayIterator as u16)),
            Some(fs),
        );
        let arr = self.reg_val(src);
        self.emit_guard_standard_array_shape(arr, fs);
        let arr_slot = self.reg_count + 1 + loop_id * 2;
        let idx_slot = arr_slot + 1;
        let zero = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_i32(0)));
        self.state[arr_slot] = arr;
        self.state_ty[arr_slot] = TypeSet::OBJECT;
        self.state[idx_slot] = zero;
        self.state_ty[idx_slot] = TypeSet::INT32;
        Ok(())
    }

    /// Emits fused `IteratorNext` + `IteratorDone` + `JumpIfTrue(exit)` + `IteratorValue(dst)`
    /// as a direct dense-array indexed step, terminating the header block.
    pub(super) fn emit_for_of_step(&mut self, pc: u32) -> Result<bool, BuildFailure> {
        let Some(&loop_id) = self.for_of.by_loop_pc.get(&pc) else {
            return Err(BuildFailure::Unsupported);
        };
        let spec = self.for_of.loops[loop_id];
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let arr_slot = self.reg_count + 1 + spec.id * 2;
        let idx_slot = arr_slot + 1;
        let arr = self.state[arr_slot];
        let idx_tagged = self.state[idx_slot];

        // Re-guard standard Array shape in case loop body mutated the array's shape/prototype.
        self.emit_guard_standard_array_shape(arr, fs);
        let idx_i32 = self.b.emit_val(Op::UnboxInt32(idx_tagged), None);
        let len_i32 = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let in_bounds = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ult, idx_i32, len_i32), None);

        let (step_bb, done_bb) = (self.b.create_block(), self.b.create_block());
        self.b.terminate(Terminator::Branch {
            cond: in_bounds,
            then_target: step_bb,
            then_args: Vec::new(),
            else_target: done_bb,
            else_args: Vec::new(),
        });

        // Exhausted exit: clear virtual iterator slots and jump past `iterator_close`.
        self.b.switch_to_block(done_bb);
        let mut exit_state = self.state.clone();
        let undef = self.c_val(ConstVal::Undefined);
        exit_state[arr_slot] = undef;
        exit_state[idx_slot] = undef;
        if let Some(&after_bb) = self.pc_to_block.get(&spec.after_exit_pc) {
            self.b.terminate(Terminator::Jump {
                target: after_bb,
                args: exit_state,
            });
        } else {
            let saved = core::mem::replace(&mut self.state, exit_state);
            self.terminate_return();
            self.state = saved;
        }

        // In-bounds step: load dense element, reject hole via deopt, advance `idx`, jump to body.
        self.b.switch_to_block(step_bb);
        self.b.emit_void(Op::GuardDenseArray(arr), Some(fs));
        let elems = self.b.emit_val(
            Op::LoadField(
                arr,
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
        self.b.emit_void(Op::GuardBounds(idx_i32, cap), Some(fs));
        let elem = self.b.emit_val(Op::LoadElement(elems, idx_i32), None);
        self.b.emit_void(Op::GuardNotHole(elem), Some(fs));

        let one = self.c_i32(1);
        let next_idx = self
            .b
            .emit_val(Op::AddI32(idx_i32, one, OnOverflow::Deopt), Some(fs));
        let next_idx_boxed = self.b.emit_val(Op::BoxInt32(next_idx), None);

        self.state[idx_slot] = next_idx_boxed;
        self.state_ty[idx_slot] = TypeSet::INT32;
        self.set_reg(spec.val_reg, elem, TypeSet::ANY_JS);

        let body_bb = *self
            .pc_to_block
            .get(&spec.iter_val_pc)
            .ok_or(BuildFailure::Unsupported)?;
        self.b.terminate(Terminator::Jump {
            target: body_bb,
            args: self.state.clone(),
        });
        Ok(true)
    }

    fn emit_guard_standard_array_shape(&mut self, arr: boa_mir::ValueId, fs: boa_mir::FsId) {
        let shapes = self.snap.array_shapes.clone();
        let hit_bb = self.b.create_block();
        for shape in shapes {
            let sref = self.consts.intern(shape);
            let cond = self.b.emit_val(Op::TestShape(arr, sref), None);
            let miss_bb = self.b.create_block();
            self.b.terminate(Terminator::Branch {
                cond,
                then_target: hit_bb,
                then_args: Vec::new(),
                else_target: miss_bb,
                else_args: Vec::new(),
            });
            self.b.switch_to_block(miss_bb);
        }
        self.b.terminate(Terminator::Deopt {
            fs,
            reason: DeoptReason::ShapeMismatch,
        });
        self.b.switch_to_block(hit_bb);
    }
}

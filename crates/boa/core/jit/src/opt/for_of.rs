//! Conservative bytecode pattern recognition and T2 MIR lowering for standard synchronous
//! `for (const x of arr)` loops over dense `Array`s.
//!
//! Recognizes the exact exception-closing handler pairs emitted by
//! `ByteCompiler::compile_for_of_loop`, verifies that *every* `CodeBlock::handlers` entry belongs
//! to a verified `for-of` loop (rejecting user `try/catch/finally` handlers), and lowers the
//! iteration directly onto virtual `(arr, idx)` SSA state slots with exact deoptimization
//! restoration into `CallFrame::iterators`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{ELEMENTS_CAPACITY_OFFSET, OBJECT_ELEMENTS_OFFSET, RuntimeFn};
use boa_mir::{
    BitOp, ConstVal, DeoptReason, FieldKind, IntCmp, IntrinsicOp, JsTypeTag, OnOverflow, Op,
    ProtectorId, Repr, Terminator, TypeSet,
};
use rustc_hash::FxHashMap;

use boa_core::object::protectors::ProtectorKind;
use boa_core::vm::code_block::Handler;
use boa_core::vm::opcode::{Instruction, RegisterOperand};

use super::graph::{BuildFailure, DecodedInst, GraphCtx, branch_target};
use super::helpers::{
    ITER_STEP_DEOPT_BITS, ITER_STEP_MODE_DISCARD, ITER_STEP_MODE_ENTRY_BOTH,
    ITER_STEP_MODE_ENTRY_KEY, ITER_STEP_MODE_ENTRY_VALUE, ITER_STEP_MODE_NORMAL,
};
use super::snapshot::u32_off;

/// Maximum number of verified `for-of` / `for-in` loops per T2-compiled function.
const MAX_FOR_OF_LOOPS: usize = 8;

/// Verified `[key, value]` entry-destructuring metadata emitted by
/// `ByteCompiler::compile_entry_binding` for `for (const [k, v] of expr)` loops.
#[derive(Debug, Clone, Copy)]
pub(super) struct ForOfEntrySpec {
    /// Start PC of the cold fallback destructuring branch (`JumpIfFalse` target).
    pub(super) slow_pc: u32,
    /// First PC of the user loop body after the `if (fast) { ... } else { ... }` join.
    pub(super) after_if_pc: u32,
    /// Local binding register receiving `key` in the fast branch.
    pub(super) key_local: RegisterOperand,
    /// Local binding register receiving `value` in the fast branch.
    pub(super) val_local: RegisterOperand,
}

/// Verified bytecode layout of a single synchronous `for (const x of expr)`,
/// `for (const [k, v] of expr)`, or `for (var k in obj)` loop.
#[derive(Debug, Clone, Copy)]
pub(super) struct ForOfLoopSpec {
    /// Zero-based index into `ForOfPlan::loops` (ascending by iterator-create PC).
    pub(super) id: usize,
    /// `true` for `CreateForInIterator` loops (3 virtual slots: `[obj, keys, idx]`),
    /// `false` for `GetIterator` `for-of` loops (2 virtual slots: `[arr, idx]`).
    pub(super) is_for_in: bool,
    /// Slot offset relative to `base_slots = reg_count + 1`.
    pub(super) slot_offset: usize,
    /// PC of `Instruction::IteratorNext` (loop header).
    pub(super) loop_pc: u32,
    /// PC of `Instruction::IteratorDone` (immediately after `IteratorNext`).
    pub(super) done_pc: u32,
    /// PC of `Instruction::IteratorValue` or `Instruction::IteratorEntry`.
    pub(super) iter_val_pc: u32,
    /// First PC of the user loop body (`iter_val_pc`'s `next_pc`, or `entry.after_if_pc`).
    pub(super) body_start_pc: u32,
    /// Target register written by `IteratorValue` (or `entry.val_local`).
    pub(super) val_reg: RegisterOperand,
    /// Optional `[k, v]` entry-binding spec when header uses `Instruction::IteratorEntry`.
    pub(super) entry: Option<ForOfEntrySpec>,
    /// PC of the cold exception-close `catch` block (`h1.end`), or `continue_pc` for `for-in`.
    pub(super) catch_pc: u32,
    /// PC of `Instruction::JumpLoop { address: loop_pc }`.
    pub(super) continue_pc: u32,
    /// PC immediately following the normal-exit `iterator_close(false)` sequence.
    pub(super) after_exit_pc: u32,
}

/// Verified per-function `for-of` / `for-in` loop lowering plan.
#[derive(Debug, Clone, Default)]
pub(super) struct ForOfPlan {
    pub(super) loops: Vec<ForOfLoopSpec>,
    pub(super) by_get_iter: FxHashMap<u32, usize>,
    pub(super) by_create_for_in: FxHashMap<u32, usize>,
    pub(super) by_loop_pc: FxHashMap<u32, usize>,
    pub(super) by_iter_val: FxHashMap<u32, usize>,
    pub(super) total_extra_slots: usize,
    pub(super) for_in_mask: u16,
}

impl ForOfPlan {
    /// Number of extra virtual iterator state slots appended after `reg_count + 1`.
    #[inline]
    pub(super) const fn extra_slots(&self) -> usize {
        self.total_extra_slots
    }

    /// Number of verified `for-of`/`for-in` loops (`<= MAX_FOR_OF_LOOPS`).
    #[inline]
    pub(super) fn loop_count(&self) -> u8 {
        #[allow(clippy::cast_possible_truncation)]
        {
            self.loops.len() as u8
        }
    }

    /// Returns `true` when at least one loop in this plan is a `for-of` loop (requiring
    /// `ArrayIterator` protector close checks on abnormal throw unwind).
    #[inline]
    pub(super) fn has_for_of(&self) -> bool {
        self.loops.iter().any(|s| !s.is_for_in)
    }

    /// Maps an extra virtual slot index `rel = slot - (reg_count + 1)` back to its `loop_id`.
    #[inline]
    pub(super) fn slot_to_loop(&self, rel: usize) -> Option<usize> {
        for spec in &self.loops {
            let width = if spec.is_for_in { 3 } else { 2 };
            if rel >= spec.slot_offset && rel < spec.slot_offset + width {
                return Some(spec.id);
            }
        }
        None
    }

    /// Returns `true` when `loop_id`'s virtual iterator is logically on `frame.iterators` at `pc`.
    #[inline]
    pub(super) fn is_active_at(&self, loop_id: usize, pc: u32) -> bool {
        let Some(spec) = self.loops.get(loop_id) else {
            return false;
        };
        pc >= spec.loop_pc && pc <= spec.continue_pc
    }

    /// Returns `true` when `pc` is any of the verified `for-of` / `for-in` header opcodes.
    #[inline]
    pub(super) fn is_managed_pc(&self, pc: u32) -> bool {
        self.by_get_iter.contains_key(&pc)
            || self.by_create_for_in.contains_key(&pc)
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

/// Validates that `handlers` and any `CreateForInIterator` loops consist exclusively of standard
/// synchronous `for-of` / `for-in` patterns (`ByteCompiler::compile_for_of_loop` /
/// `compile_for_in_loop`) with no early `break`/`return` iterator closes inside loop bodies.
/// Returns `Some(empty)` when neither handlers nor `for-in` loops exist, or `None` to reject T2.
pub(super) fn analyze_for_of_handlers(
    decoded: &[DecodedInst],
    handlers: &[Handler],
) -> Option<ForOfPlan> {
    let has_for_in = decoded
        .iter()
        .any(|d| matches!(d.instr, Instruction::CreateForInIterator { .. }));
    if handlers.is_empty() && !has_for_in {
        return Some(ForOfPlan::default());
    }
    if handlers.len() > MAX_FOR_OF_LOOPS * 6 {
        return None;
    }

    let pc_to_idx: FxHashMap<u32, usize> =
        decoded.iter().enumerate().map(|(i, d)| (d.pc, i)).collect();
    let mut claimed = vec![false; handlers.len()];
    let mut skip_ranges: Vec<(u32, u32)> = Vec::new();
    let mut plan = ForOfPlan::default();

    for (i, item) in decoded.iter().enumerate() {
        if skip_ranges
            .iter()
            .any(|&(s, e)| item.pc >= s && item.pc < e)
        {
            continue;
        }
        if matches!(item.instr, Instruction::CreateForInIterator { .. }) {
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
            let done_pc = header[1].pc;
            let iter_val_pc = header[3].pc;
            let body_start_pc = header[3].next_pc;
            let exit_pc = u32::from(exit_addr);
            let exit_idx = *pc_to_idx.get(&exit_pc)?;
            if exit_idx == 0 {
                return None;
            }
            let Instruction::JumpLoop { address: back_addr } = decoded[exit_idx - 1].instr else {
                return None;
            };
            if u32::from(back_addr) != loop_pc {
                return None;
            }
            let continue_pc = decoded[exit_idx - 1].pc;
            let (_, after_exit_pc) = match_sync_iterator_close(decoded, exit_idx)?;

            // Conservatively forbid early `Return` / `IteratorPop` / `GetAsyncIterator` /
            // `GetIterator` inside `for-in` bodies and any branch escaping `[loop_pc, continue_pc]`
            // (allowing `continue;` back to `loop_pc` and nested `for-in` loops).
            let body_start_idx = *pc_to_idx.get(&body_start_pc)?;
            if body_start_idx > exit_idx - 1 {
                return None;
            }
            if decoded[body_start_idx..exit_idx - 1].iter().any(|d| {
                let escapes_body = branch_target(&d.instr)
                    .is_some_and(|t| t < loop_pc || t > continue_pc)
                    || matches!(
                        d.instr,
                        Instruction::JumpTable { ref addresses, .. }
                            if addresses.iter().any(|&a| {
                                let t = u32::from(a);
                                t < loop_pc || t > continue_pc
                            })
                    );
                escapes_body
                    || matches!(
                        d.instr,
                        Instruction::Return
                            | Instruction::IteratorPop { .. }
                            | Instruction::GetAsyncIterator { .. }
                            | Instruction::GetIterator { .. }
                    )
            }) {
                return None;
            }

            let id = plan.loops.len();
            let slot_offset = plan.total_extra_slots;
            plan.total_extra_slots += 3;
            plan.for_in_mask |= 1u16 << id;
            plan.by_create_for_in.insert(item.pc, id);
            plan.by_loop_pc.insert(loop_pc, id);
            plan.by_iter_val.insert(iter_val_pc, id);
            plan.loops.push(ForOfLoopSpec {
                id,
                is_for_in: true,
                slot_offset,
                loop_pc,
                done_pc,
                iter_val_pc,
                body_start_pc,
                val_reg,
                entry: None,
                catch_pc: continue_pc,
                continue_pc,
                after_exit_pc,
            });
            continue;
        }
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
        let loop_pc = header[0].pc;
        let done_pc = header[1].pc;
        let iter_val_pc = header[3].pc;
        let handler_start_pc = header[3].next_pc;
        let exit_pc = u32::from(exit_addr);

        let (val_reg, body_start_pc, entry) = match header[3].instr {
            Instruction::IteratorValue { dst } => (dst, handler_start_pc, None),
            Instruction::IteratorEntry { key, value, fast } => {
                let fast_slice = decoded.get(i + 5..i + 9)?;
                let Instruction::JumpIfFalse {
                    address: slow_addr,
                    value: entry_fast,
                } = fast_slice[0].instr
                else {
                    return None;
                };
                if usize::from(entry_fast) != usize::from(fast) {
                    return None;
                }
                let Instruction::Move {
                    dst: key_local,
                    src: key_src,
                } = fast_slice[1].instr
                else {
                    return None;
                };
                let Instruction::Move {
                    dst: val_local,
                    src: val_src,
                } = fast_slice[2].instr
                else {
                    return None;
                };
                let Instruction::Jump {
                    address: after_if_addr,
                } = fast_slice[3].instr
                else {
                    return None;
                };
                if usize::from(key_src) != usize::from(key)
                    || usize::from(val_src) != usize::from(value)
                    || usize::from(key_local) == usize::from(val_local)
                {
                    return None;
                }
                let slow_pc = u32::from(slow_addr);
                let after_if_pc = u32::from(after_if_addr);
                if slow_pc != fast_slice[3].next_pc || after_if_pc <= slow_pc {
                    return None;
                }
                (
                    val_local,
                    after_if_pc,
                    Some(ForOfEntrySpec {
                        slow_pc,
                        after_if_pc,
                        key_local,
                        val_local,
                    }),
                )
            }
            _ => return None,
        };

        // Claim outer body handler `h1`: starts immediately after `IteratorValue`/`IteratorEntry`.
        let h1_idx = handlers.iter().enumerate().position(|(hi, h)| {
            !claimed[hi]
                && u32::from(h.start) == handler_start_pc
                && u32::from(h.end) > handler_start_pc
        })?;
        let h1 = handlers[h1_idx];
        let catch_pc = u32::from(h1.end);
        if body_start_pc >= catch_pc {
            return None;
        }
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

        // Conservatively forbid early `IteratorReturn` / `IteratorPop` / `Return` and any branch
        // escaping `[body_start_pc, continue_pc]` (such as `break` jumping to `exit_pc`, or
        // labeled `break`/`continue` jumping to an outer loop) inside the body. Nested `for-of`
        // loops without early exits remain allowed because their own branches stay inside the
        // enclosing `[body_start_pc, continue_pc]` range and are validated on their own iteration.
        let body_start_idx = *pc_to_idx.get(&body_start_pc)?;
        if decoded[body_start_idx..catch_idx - 1].iter().any(|d| {
            let escapes_body = branch_target(&d.instr)
                .is_some_and(|t| t < body_start_pc || t > continue_pc)
                || matches!(
                    d.instr,
                    Instruction::JumpTable { ref addresses, .. }
                        if addresses.iter().any(|&a| {
                            let t = u32::from(a);
                            t < body_start_pc || t > continue_pc
                        })
                );
            escapes_body
                || matches!(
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
        if let Some(es) = entry {
            for (hi, h) in handlers.iter().enumerate() {
                if !claimed[hi]
                    && u32::from(h.start) >= es.slow_pc
                    && u32::from(h.end) <= es.after_if_pc
                {
                    claimed[hi] = true;
                }
            }
            skip_ranges.push((es.slow_pc, es.after_if_pc));
        }
        let id = plan.loops.len();
        let slot_offset = plan.total_extra_slots;
        plan.total_extra_slots += 2;
        plan.by_get_iter.insert(item.pc, id);
        plan.by_loop_pc.insert(loop_pc, id);
        plan.by_iter_val.insert(iter_val_pc, id);
        plan.loops.push(ForOfLoopSpec {
            id,
            is_for_in: false,
            slot_offset,
            loop_pc,
            done_pc,
            iter_val_pc,
            body_start_pc,
            val_reg,
            entry,
            catch_pc,
            continue_pc,
            after_exit_pc,
        });
    }

    if !claimed.iter().all(|&c| c) || plan.loops.is_empty() {
        return None;
    }

    // Verify no unmanaged `IteratorReturn` appears inside any loop body outside claimed blocks.
    let mut managed_close_ranges: Vec<(u32, u32)> =
        Vec::with_capacity(plan.loops.len() * 2 + skip_ranges.len());
    for spec in &plan.loops {
        if !spec.is_for_in {
            managed_close_ranges.push((spec.catch_pc, spec.continue_pc));
        }
        managed_close_ranges.push((spec.continue_pc, spec.after_exit_pc));
    }
    managed_close_ranges.extend(skip_ranges);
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
    /// Emits T2 virtual slot initialization for `Instruction::GetIterator { src }` matching a
    /// verified `ForOfLoopSpec`: standard dense `Array`s take the zero-allocation indexed fast
    /// path (`idx >= 0`), while any other synchronous iterable (such as `RegExpStringIterator`)
    /// uses `RuntimeFn::GetSyncIter` storing a negative `Int32` iterator-stack handle.
    pub(super) fn emit_for_of_get_iterator(
        &mut self,
        src: RegisterOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let Some(&loop_id) = self.for_of.by_get_iter.get(&pc) else {
            return Err(BuildFailure::Unsupported);
        };
        let spec = self.for_of.loops[loop_id];
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let arr_slot = self.frame.reg_count + 1 + spec.slot_offset;
        let idx_slot = arr_slot + 1;
        let src_val = self.reg_val(src);
        let undef = self.c_val(ConstVal::Undefined);

        // Post-GetIterator FrameState: if user `[Symbol.iterator]()` invalidated this T2 code
        // while succeeding, resume directly at `IteratorNext` with the pushed iterator active.
        let saved_arr = self.frame.state[arr_slot];
        let saved_idx = self.frame.state[idx_slot];
        self.frame.state[arr_slot] = undef;
        self.frame.state[idx_slot] = undef;
        let idx_reg =
            RegisterOperand::from(u32::try_from(idx_slot).map_err(|_| BuildFailure::Unsupported)?);
        let after_get_fs_id = self
            .after_call_frame_state(spec.loop_pc, idx_reg)
            .ok_or(BuildFailure::Unsupported)?;
        self.frame.state[arr_slot] = saved_arr;
        self.frame.state[idx_slot] = saved_idx;

        if spec.entry.is_some() || self.frame.snap.array_shapes.is_empty() {
            self.is_pure_read_only = false;
            let neg_idx = self.b.emit_val(
                Op::CallRuntime(RuntimeFn::GetSyncIter, vec![src_val]),
                Some(after_get_fs_id),
            );
            let deopt_sentinel = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_bits(
                ITER_STEP_DEOPT_BITS,
            )));
            let is_deopt = self
                .b
                .emit_val(Op::CmpTaggedIdentity(neg_idx, deopt_sentinel), None);
            let (deopt_bb, cont_bb) = (self.b.create_block(), self.b.create_block());
            self.b.br(is_deopt, deopt_bb, cont_bb);
            self.b.switch_to_block(deopt_bb);
            self.b.terminate(Terminator::Deopt {
                fs,
                reason: DeoptReason::GuardFail,
            });
            self.b.switch_to_block(cont_bb);
            self.frame.state[arr_slot] = undef;
            self.frame.state_ty[arr_slot] = TypeSet::UNDEFINED;
            self.frame.state[idx_slot] = neg_idx;
            self.frame.state_ty[idx_slot] = TypeSet::INT32;
            return Ok(());
        }

        let (arr_hit_bb, gen_bb, merge_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let m_arr = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let m_idx = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::INT32);

        let shapes = self.frame.snap.array_shapes.clone();
        for shape in shapes {
            let sref = self.consts.intern(shape);
            let cond = self.b.emit_val(Op::TestShape(src_val, sref), None);
            let miss_bb = self.b.create_block();
            self.b.br(cond, arr_hit_bb, miss_bb);
            self.b.switch_to_block(miss_bb);
        }
        self.b.jmp(gen_bb);

        self.b.switch_to_block(arr_hit_bb);
        self.b.emit_void(
            Op::GuardProtector(ProtectorId::new(ProtectorKind::ArrayIterator as u16)),
            Some(fs),
        );
        let zero = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_i32(0)));
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![src_val, zero],
        });

        self.b.switch_to_block(gen_bb);
        self.is_pure_read_only = false;
        let neg_idx = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::GetSyncIter, vec![src_val]),
            Some(after_get_fs_id),
        );
        let deopt_sentinel = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_bits(
            ITER_STEP_DEOPT_BITS,
        )));
        let is_deopt = self
            .b
            .emit_val(Op::CmpTaggedIdentity(neg_idx, deopt_sentinel), None);
        let (deopt_bb, cont_bb) = (self.b.create_block(), self.b.create_block());
        self.b.br(is_deopt, deopt_bb, cont_bb);
        self.b.switch_to_block(deopt_bb);
        self.b.terminate(Terminator::Deopt {
            fs,
            reason: DeoptReason::GuardFail,
        });
        self.b.switch_to_block(cont_bb);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![undef, neg_idx],
        });

        self.b.switch_to_block(merge_bb);
        self.frame.state[arr_slot] = m_arr;
        self.frame.state_ty[arr_slot] = TypeSet::ANY_JS;
        self.frame.state[idx_slot] = m_idx;
        self.frame.state_ty[idx_slot] = TypeSet::INT32;
        Ok(())
    }

    /// Emits T2 virtual slot initialization for `Instruction::CreateForInIterator { value }`:
    /// invokes `RuntimeFn::CreateForInIter` which returns either a cached `ElementsCell` enum-cache
    /// (`[orig_shape, proto_validity_or_null, key_0..key_{N-1}]`) or a negative `Int32` iterator
    /// stack handle for non-fast targets.
    pub(super) fn emit_for_in_create(
        &mut self,
        src: RegisterOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let Some(&loop_id) = self.for_of.by_create_for_in.get(&pc) else {
            return Err(BuildFailure::Unsupported);
        };
        let spec = self.for_of.loops[loop_id];
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let obj_slot = self.frame.reg_count + 1 + spec.slot_offset;
        let keys_slot = obj_slot + 1;
        let idx_slot = obj_slot + 2;
        let src_val = self.reg_val(src);
        let undef = self.c_val(ConstVal::Undefined);
        let zero_raw = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_i32(0)));

        // Post-CreateForInIter FrameState: if invalidated during `CreateForInIter`, store result
        // into `keys_slot` with `obj_slot = src_val`, `idx_slot = 0` so `deopt.rs` materializes
        // either the fast enum-cache (`keys_slot` = ElementsCell) or slow handle (`keys_slot < 0`).
        let saved_obj = self.frame.state[obj_slot];
        let saved_keys = self.frame.state[keys_slot];
        let saved_idx = self.frame.state[idx_slot];
        self.frame.state[obj_slot] = src_val;
        self.frame.state[keys_slot] = undef;
        self.frame.state[idx_slot] = zero_raw;
        let keys_reg =
            RegisterOperand::from(u32::try_from(keys_slot).map_err(|_| BuildFailure::Unsupported)?);
        let after_create_fs = self
            .after_call_frame_state(spec.loop_pc, keys_reg)
            .ok_or(BuildFailure::Unsupported)?;
        self.frame.state[obj_slot] = saved_obj;
        self.frame.state[keys_slot] = saved_keys;
        self.frame.state[idx_slot] = saved_idx;

        self.is_pure_read_only = false;
        let res = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::CreateForInIter, vec![src_val]),
            Some(after_create_fs),
        );
        let deopt_sentinel = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_bits(
            ITER_STEP_DEOPT_BITS,
        )));
        let is_deopt = self
            .b
            .emit_val(Op::CmpTaggedIdentity(res, deopt_sentinel), None);
        let (deopt_bb, chk_kind_bb, fast_bb, gen_bb, merge_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let m_obj = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let m_keys = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let m_idx = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::INT32);

        self.b.br(is_deopt, deopt_bb, chk_kind_bb);

        self.b.switch_to_block(deopt_bb);
        self.b.terminate(Terminator::Deopt {
            fs,
            reason: DeoptReason::GuardFail,
        });

        self.b.switch_to_block(chk_kind_bb);
        let is_neg_handle = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::TestTypeTag(res, JsTypeTag::Number)),
            None,
        );
        self.b.br(is_neg_handle, gen_bb, fast_bb);

        self.b.switch_to_block(fast_bb);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![src_val, res, zero_raw],
        });

        self.b.switch_to_block(gen_bb);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![undef, undef, res],
        });

        self.b.switch_to_block(merge_bb);
        self.frame.state[obj_slot] = m_obj;
        self.frame.state_ty[obj_slot] = TypeSet::ANY_JS;
        self.frame.state[keys_slot] = m_keys;
        self.frame.state_ty[keys_slot] = TypeSet::ANY_JS;
        self.frame.state[idx_slot] = m_idx;
        self.frame.state_ty[idx_slot] = TypeSet::INT32;
        Ok(())
    }

    /// Emits fused `IteratorNext` + `IteratorDone` + `JumpIfTrue(exit)` + `IteratorValue(dst)`
    /// for a verified `for-in` loop: zero-C-call inline enum-cache stepping (`idx >= 0`) with
    /// shape/elements/prototype-validity checks, plus generic `IterStep` fallback (`idx < 0`).
    fn emit_for_in_step(
        &mut self,
        spec: ForOfLoopSpec,
        fs: boa_mir::FsId,
        done_fs: boa_mir::FsId,
    ) -> Result<bool, BuildFailure> {
        let obj_slot = self.frame.reg_count + 1 + spec.slot_offset;
        let keys_slot = obj_slot + 1;
        let idx_slot = obj_slot + 2;
        let obj = self.frame.state[obj_slot];
        let keys = self.frame.state[keys_slot];
        let idx_tagged = self.frame.state[idx_slot];

        let body_bb = *self
            .frame
            .pc_to_block
            .get(&spec.iter_val_pc)
            .ok_or(BuildFailure::Unsupported)?;

        let idx_i32 = self.b.emit_val(Op::UnboxInt32(idx_tagged), None);
        let zero = self.c_i32(0);
        let is_fast_mode = self.b.emit_val(Op::CmpI32(IntCmp::Ge, idx_i32, zero), None);

        let (fast_bb, gen_bb, done_bb, deopt_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.br(is_fast_mode, fast_bb, gen_bb);

        self.b.switch_to_block(deopt_bb);
        self.b.terminate(Terminator::Deopt {
            fs,
            reason: DeoptReason::GuardFail,
        });

        // Exhausted exit shared by fast & generic modes.
        self.b.switch_to_block(done_bb);
        let mut exit_state = self.frame.state.clone();
        let undef = self.c_val(ConstVal::Undefined);
        exit_state[obj_slot] = undef;
        exit_state[keys_slot] = undef;
        exit_state[idx_slot] = undef;
        if let Some(&after_bb) = self.frame.pc_to_block.get(&spec.after_exit_pc) {
            self.b.terminate(Terminator::Jump {
                target: after_bb,
                args: exit_state,
            });
        } else {
            let saved = core::mem::replace(&mut self.frame.state, exit_state);
            self.terminate_return();
            self.frame.state = saved;
        }

        // Fast mode: pure inline machine code reading `keys_cell[idx + 2]`.
        self.b.switch_to_block(fast_bb);
        let cap = self.b.emit_val(
            Op::LoadField(
                keys,
                FieldKind::Fixed,
                u32_off(ELEMENTS_CAPACITY_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let two = self.c_i32(2);
        let slot_idx = self
            .b
            .emit_val(Op::AddI32(idx_i32, two, OnOverflow::Wrap), None);
        let in_bounds = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ult, slot_idx, cap), None);
        let chk_shape_bb = self.b.create_block();
        self.b.br(in_bounds, chk_shape_bb, done_bb);

        // Verify `obj`'s hidden shape is unchanged (catches property deletion/transition).
        self.b.switch_to_block(chk_shape_bb);
        let expected_shape = self.b.emit_val(Op::LoadElement(keys, zero), None);
        let shape_ok = self
            .b
            .emit_val(Op::TestShapeDynamic(obj, expected_shape), None);
        let chk_elems_bb = self.b.create_block();
        self.b.br(shape_ok, chk_elems_bb, deopt_bb);

        // Verify `obj` still has no indexed elements (`elements == NULL`).
        self.b.switch_to_block(chk_elems_bb);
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
        let no_elems = self.b.emit_val(Op::CmpTaggedIdentity(elems, null_v), None);
        let chk_proto_bb = self.b.create_block();
        self.b.br(no_elems, chk_proto_bb, deopt_bb);

        // Verify prototype chain ValidityCell (if present) is still valid.
        self.b.switch_to_block(chk_proto_bb);
        let one = self.c_i32(1);
        let proto_val = self.b.emit_val(Op::LoadElement(keys, one), None);
        let proto_is_null = self
            .b
            .emit_val(Op::CmpTaggedIdentity(proto_val, null_v), None);
        let (chk_proto_valid_bb, load_key_bb) = (self.b.create_block(), self.b.create_block());
        self.b.br(proto_is_null, load_key_bb, chk_proto_valid_bb);

        self.b.switch_to_block(chk_proto_valid_bb);
        let vword = self.b.emit_val(
            Op::LoadField(proto_val, FieldKind::Fixed, 8, Repr::Int32),
            None,
        );
        let mask_ff = self.c_i32(0xFF);
        let vbyte = self
            .b
            .emit_val(Op::BitOpI32(BitOp::And, vword, mask_ff), None);
        let proto_ok = self.b.emit_val(Op::CmpI32(IntCmp::Ne, vbyte, zero), None);
        self.b.br(proto_ok, load_key_bb, deopt_bb);

        self.b.switch_to_block(load_key_bb);
        let key_val = self.b.emit_val(Op::LoadElement(keys, slot_idx), None);
        let next_idx = self
            .b
            .emit_val(Op::AddI32(idx_i32, one, OnOverflow::Deopt), Some(fs));
        let next_idx_boxed = self.b.emit_val(Op::BoxInt32(next_idx), None);

        let mut fast_body_state = self.frame.state.clone();
        fast_body_state[idx_slot] = next_idx_boxed;
        fast_body_state[usize::from(spec.val_reg)] = key_val;
        self.b.terminate(Terminator::Jump {
            target: body_bb,
            args: fast_body_state,
        });

        // Slow mode: generic `ForInIterator` pushed on `frame.iterators`.
        self.b.switch_to_block(gen_bb);
        self.is_pure_read_only = false;
        let mode_val = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_i32(
            ITER_STEP_MODE_NORMAL,
        )));
        let gen_val = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::IterStep, vec![idx_tagged, mode_val]),
            Some(done_fs),
        );
        let hole = self.c_val(ConstVal::Hole);
        let is_done = self.b.emit_val(Op::CmpTaggedIdentity(gen_val, hole), None);
        let gen_body_bb = self.b.create_block();
        self.b.br(is_done, done_bb, gen_body_bb);

        self.b.switch_to_block(gen_body_bb);
        let mut gen_body_state = self.frame.state.clone();
        gen_body_state[usize::from(spec.val_reg)] = gen_val;
        self.b.terminate(Terminator::Jump {
            target: body_bb,
            args: gen_body_state,
        });
        Ok(true)
    }

    /// Emits fused `IteratorNext` + `IteratorDone` + `JumpIfTrue(exit)` + `IteratorValue(dst)`
    /// dispatching between the zero-overhead dense-array indexed fast path (`idx >= 0`) and the
    /// general synchronous iterator helper (`idx < 0`), terminating the header block.
    pub(super) fn emit_for_of_step(&mut self, pc: u32) -> Result<bool, BuildFailure> {
        let Some(&loop_id) = self.for_of.by_loop_pc.get(&pc) else {
            return Err(BuildFailure::Unsupported);
        };
        let spec = self.for_of.loops[loop_id];
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let done_fs = self
            .frame_state(spec.done_pc)
            .ok_or(BuildFailure::Unsupported)?;
        if spec.is_for_in {
            return self.emit_for_in_step(spec, fs, done_fs);
        }
        let arr_slot = self.frame.reg_count + 1 + spec.slot_offset;
        let idx_slot = arr_slot + 1;
        let arr = self.frame.state[arr_slot];
        let idx_tagged = self.frame.state[idx_slot];

        if let Some(entry) = spec.entry {
            return self.emit_for_of_entry_step(spec, entry, fs, done_fs, arr_slot, idx_slot);
        }

        let body_bb = *self
            .frame
            .pc_to_block
            .get(&spec.iter_val_pc)
            .ok_or(BuildFailure::Unsupported)?;

        let idx_i32 = self.b.emit_val(Op::UnboxInt32(idx_tagged), None);
        let zero = self.c_i32(0);
        let is_arr_mode = self.b.emit_val(Op::CmpI32(IntCmp::Ge, idx_i32, zero), None);

        let (arr_bb, gen_bb, done_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.br(is_arr_mode, arr_bb, gen_bb);

        // Exhausted exit shared by both modes: clear virtual slots and jump past `iterator_close`.
        self.b.switch_to_block(done_bb);
        let mut exit_state = self.frame.state.clone();
        let undef = self.c_val(ConstVal::Undefined);
        exit_state[arr_slot] = undef;
        exit_state[idx_slot] = undef;
        if let Some(&after_bb) = self.frame.pc_to_block.get(&spec.after_exit_pc) {
            self.b.terminate(Terminator::Jump {
                target: after_bb,
                args: exit_state,
            });
        } else {
            let saved = core::mem::replace(&mut self.frame.state, exit_state);
            self.terminate_return();
            self.frame.state = saved;
        }

        // Mode 1: dense standard Array indexed step.
        self.b.switch_to_block(arr_bb);
        self.emit_guard_standard_array_shape(arr, fs);
        let len_i32 = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let in_bounds = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ult, idx_i32, len_i32), None);
        let step_bb = self.b.create_block();
        self.b.br(in_bounds, step_bb, done_bb);

        self.b.switch_to_block(step_bb);
        // `emit_guard_standard_array_shape` in `arr_bb` already proved `arr` has one of the 7
        // standard dense array shapes, and `GuardObject(elems)` below rejects empty `NULL` backing.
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

        let mut arr_body_state = self.frame.state.clone();
        arr_body_state[idx_slot] = next_idx_boxed;
        arr_body_state[usize::from(spec.val_reg)] = elem;
        self.b.terminate(Terminator::Jump {
            target: body_bb,
            args: arr_body_state,
        });

        // Mode 2: generic synchronous iterator step (`RegExpStringIterator`, Map/Set, custom).
        self.b.switch_to_block(gen_bb);
        self.is_pure_read_only = false;
        let live_at_body = self
            .frame
            .live_in
            .get(&spec.body_start_pc)
            .copied()
            .unwrap_or(u128::MAX);
        let val_idx = usize::from(spec.val_reg);
        let val_dead = val_idx < 128 && ((live_at_body >> val_idx) & 1) == 0;
        let step_mode = if val_dead {
            ITER_STEP_MODE_DISCARD
        } else {
            ITER_STEP_MODE_NORMAL
        };
        let mode_val = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_i32(step_mode)));
        let gen_val = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::IterStep, vec![idx_tagged, mode_val]),
            Some(done_fs),
        );
        let hole = self.c_val(ConstVal::Hole);
        let is_done = self.b.emit_val(Op::CmpTaggedIdentity(gen_val, hole), None);
        let gen_body_bb = self.b.create_block();
        self.b.br(is_done, done_bb, gen_body_bb);

        self.b.switch_to_block(gen_body_bb);
        let mut gen_body_state = self.frame.state.clone();
        gen_body_state[usize::from(spec.val_reg)] = gen_val;
        self.b.terminate(Terminator::Jump {
            target: body_bb,
            args: gen_body_state,
        });
        Ok(true)
    }

    fn emit_for_of_entry_step(
        &mut self,
        spec: ForOfLoopSpec,
        entry: ForOfEntrySpec,
        fs: boa_mir::FsId,
        done_fs: boa_mir::FsId,
        arr_slot: usize,
        idx_slot: usize,
    ) -> Result<bool, BuildFailure> {
        let live_at_body = self
            .frame
            .live_in
            .get(&entry.after_if_pc)
            .copied()
            .unwrap_or(u128::MAX);
        let k_idx = usize::from(entry.key_local);
        let v_idx = usize::from(entry.val_local);
        let key_live = k_idx >= 128 || ((live_at_body >> k_idx) & 1) != 0;
        let val_live = v_idx >= 128 || ((live_at_body >> v_idx) & 1) != 0;
        let both_live = key_live && val_live;
        let step_mode = if both_live {
            ITER_STEP_MODE_ENTRY_BOTH
        } else if key_live {
            ITER_STEP_MODE_ENTRY_KEY
        } else {
            ITER_STEP_MODE_ENTRY_VALUE
        };
        let body_bb = *self
            .frame
            .pc_to_block
            .get(&entry.after_if_pc)
            .ok_or(BuildFailure::Unsupported)?;
        let idx_tagged = self.frame.state[idx_slot];

        self.is_pure_read_only = false;
        self.b.emit_void(
            Op::GuardProtector(ProtectorId::new(ProtectorKind::ArrayIterator as u16)),
            Some(fs),
        );
        let mode_val = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_i32(step_mode)));
        let gen_val = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::IterStep, vec![idx_tagged, mode_val]),
            Some(done_fs),
        );
        let deopt_sentinel = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_bits(
            ITER_STEP_DEOPT_BITS,
        )));
        let need_deopt = self
            .b
            .emit_val(Op::CmpTaggedIdentity(gen_val, deopt_sentinel), None);
        let (deopt_bb, check_done_bb, done_bb, body_jump_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.br(need_deopt, deopt_bb, check_done_bb);

        self.b.switch_to_block(deopt_bb);
        self.b.terminate(Terminator::Deopt {
            fs,
            reason: DeoptReason::GuardFail,
        });

        self.b.switch_to_block(check_done_bb);
        let hole = self.c_val(ConstVal::Hole);
        let is_done = self.b.emit_val(Op::CmpTaggedIdentity(gen_val, hole), None);
        self.b.br(is_done, done_bb, body_jump_bb);

        self.b.switch_to_block(done_bb);
        let mut exit_state = self.frame.state.clone();
        let undef = self.c_val(ConstVal::Undefined);
        exit_state[arr_slot] = undef;
        exit_state[idx_slot] = undef;
        if let Some(&after_bb) = self.frame.pc_to_block.get(&spec.after_exit_pc) {
            self.b.terminate(Terminator::Jump {
                target: after_bb,
                args: exit_state,
            });
        } else {
            let saved = core::mem::replace(&mut self.frame.state, exit_state);
            self.terminate_return();
            self.frame.state = saved;
        }

        self.b.switch_to_block(body_jump_bb);
        let mut body_state = self.frame.state.clone();
        if both_live {
            let val_v = self
                .b
                .emit_val(Op::Intrinsic(IntrinsicOp::LoadIterSecondVal), None);
            body_state[k_idx] = gen_val;
            body_state[v_idx] = val_v;
        } else {
            let undef_dead = self.c_val(ConstVal::Undefined);
            let (target_idx, dead_idx) = if key_live {
                (k_idx, v_idx)
            } else {
                (v_idx, k_idx)
            };
            body_state[target_idx] = gen_val;
            body_state[dead_idx] = undef_dead;
        }
        self.b.terminate(Terminator::Jump {
            target: body_bb,
            args: body_state,
        });
        Ok(true)
    }

    fn emit_guard_standard_array_shape(&mut self, arr: boa_mir::ValueId, fs: boa_mir::FsId) {
        let shapes = self.frame.snap.array_shapes.clone();
        let hit_bb = self.b.create_block();
        for shape in shapes {
            let sref = self.consts.intern(shape);
            let cond = self.b.emit_val(Op::TestShape(arr, sref), None);
            let miss_bb = self.b.create_block();
            self.b.br(cond, hit_bb, miss_bb);
            self.b.switch_to_block(miss_bb);
        }
        self.b.terminate(Terminator::Deopt {
            fs,
            reason: DeoptReason::ShapeMismatch,
        });
        self.b.switch_to_block(hit_bb);
    }
}

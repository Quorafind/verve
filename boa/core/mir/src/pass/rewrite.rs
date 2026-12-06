//! Safe SSA value rewriting and arena compaction helpers for MIR passes.
//!
//! Replacements update instruction operands, terminators, `FrameState` slots, and
//! `VirtualObject` fields together so deoptimization metadata stays consistent with SSA edits.

use core::hash::BuildHasher;
use std::collections::HashMap;

use crate::index::{AllocId, BlockId, FsId, Idx, IndexVec, InstId, ValueId};
use crate::ir::{
    Block, CallTarget, Def, FsValue, Func, Inst, IntrinsicOp, Op, Terminator, ValueData,
};

/// Follows `replacements` transitively to find the canonical representative of `val`.
#[must_use]
pub(crate) fn resolve_root<S: BuildHasher>(
    mut val: ValueId,
    replacements: &HashMap<ValueId, ValueId, S>,
) -> ValueId {
    for _ in 0..replacements.len() {
        let Some(&next) = replacements.get(&val).filter(|&&n| n != val) else {
            break;
        };
        val = next;
    }
    val
}

fn map_slice(xs: &mut [ValueId], map: &mut impl FnMut(ValueId) -> ValueId) {
    for x in xs {
        *x = map(*x);
    }
}

/// Rewrites every SSA [`ValueId`] operand inside `op` using `map`.
pub(crate) fn rewrite_op_operands(op: &mut Op, map: &mut impl FnMut(ValueId) -> ValueId) {
    match op {
        Op::Const(_)
        | Op::Param(_)
        | Op::LoadFrameReg(_)
        | Op::GuardValidity(_)
        | Op::GuardProtector(_)
        | Op::Allocate(_, _) => {}
        Op::GuardShape(v, _)
        | Op::TestShape(v, _)
        | Op::ToBool(v)
        | Op::GuardInt32(v)
        | Op::GuardNumber(v)
        | Op::GuardString(v)
        | Op::GuardObject(v)
        | Op::GuardNotHole(v)
        | Op::GuardNotRc(v)
        | Op::TestNotRc(v)
        | Op::GuardDenseArray(v)
        | Op::TestDenseArray(v, _)
        | Op::GuardFunction(v, _)
        | Op::UnboxInt32(v)
        | Op::UnboxFloat64(v)
        | Op::BoxInt32(v)
        | Op::BoxFloat64(v)
        | Op::Int32ToFloat64(v)
        | Op::TruncateToInt32(v)
        | Op::LoadField(v, _, _, _)
        | Op::LoadTypedData(v, _)
        | Op::LoadTypedLength(v) => *v = map(*v),
        Op::GuardBounds(a, b)
        | Op::AddI32(a, b, _)
        | Op::SubI32(a, b, _)
        | Op::MulI32(a, b, _)
        | Op::DivI32(a, b, _)
        | Op::ModI32(a, b, _)
        | Op::BitOpI32(_, a, b)
        | Op::AddF64(a, b)
        | Op::SubF64(a, b)
        | Op::MulF64(a, b)
        | Op::DivF64(a, b)
        | Op::CmpI32(_, a, b)
        | Op::CmpF64(_, a, b)
        | Op::CmpTaggedIdentity(a, b)
        | Op::StoreField(a, _, _, b, _)
        | Op::LoadElement(a, b)
        | Op::LoadTypedElement(a, b, _)
        | Op::LoadTypedRaw(a, b, _) => (*a, *b) = (map(*a), map(*b)),
        Op::GuardDenseStore(a, b, c)
        | Op::TestDenseStore(a, b, c)
        | Op::StoreElement(a, b, c, _)
        | Op::StoreTypedElement(a, b, c, _)
        | Op::StoreTypedRaw(a, b, c, _) => {
            (*a, *b, *c) = (map(*a), map(*b), map(*c));
        }
        Op::CallSelf(args) | Op::CallRuntime(_, args) => map_slice(args, map),
        Op::CallJs(target, recv, args) => {
            match target {
                CallTarget::Dynamic(v) => *v = map(*v),
                CallTarget::Known(_) | CallTarget::Direct(_) => {}
            }
            *recv = map(*recv);
            map_slice(args, map);
        }
        Op::CallNative(_, recv, args) => {
            *recv = map(*recv);
            map_slice(args, map);
        }
        Op::Intrinsic(iop) => match iop {
            IntrinsicOp::MathAbsF64(v)
            | IntrinsicOp::MathSqrtF64(v)
            | IntrinsicOp::MathFloorF64(v)
            | IntrinsicOp::MathCeilF64(v)
            | IntrinsicOp::MathTruncF64(v)
            | IntrinsicOp::MathClz32I32(v)
            | IntrinsicOp::ArrayLength(v)
            | IntrinsicOp::StringLength(v) => *v = map(*v),
            IntrinsicOp::StringConcat(a, b)
            | IntrinsicOp::MathImulI32(a, b)
            | IntrinsicOp::SetArrayLength(a, b)
            | IntrinsicOp::InitArrayHeader(a, b) => {
                (*a, *b) = (map(*a), map(*b));
            }
        },
    }
}

fn rewrite_term(
    term: &mut Terminator,
    val_map: &mut impl FnMut(ValueId) -> ValueId,
    blk_map: &mut impl FnMut(BlockId) -> BlockId,
) {
    match term {
        Terminator::Jump { target, args } => {
            *target = blk_map(*target);
            map_slice(args, val_map);
        }
        Terminator::Branch {
            cond,
            then_target,
            then_args,
            else_target,
            else_args,
        } => {
            (*cond, *then_target, *else_target) =
                (val_map(*cond), blk_map(*then_target), blk_map(*else_target));
            map_slice(then_args, val_map);
            map_slice(else_args, val_map);
        }
        Terminator::Switch {
            discr,
            cases,
            default_target,
            default_args,
        } => {
            *discr = val_map(*discr);
            for (_, target, args) in cases {
                *target = blk_map(*target);
                map_slice(args, val_map);
            }
            *default_target = blk_map(*default_target);
            map_slice(default_args, val_map);
        }
        Terminator::Return(val) => *val = val_map(*val),
        Terminator::Deopt { .. } => {}
    }
}

fn rewrite_all_frame_states(func: &mut Func, map: &mut impl FnMut(ValueId) -> FsValue) {
    let mut patch = |slot: &mut FsValue| {
        if let FsValue::Value(v) = *slot {
            *slot = map(v);
        }
    };
    for i in 0..func.frame_states.len() {
        let fs = &mut func.frame_states[FsId::from_index(i)];
        patch(&mut fs.this);
        patch(&mut fs.context);
        for slot in fs.args.iter_mut().chain(fs.registers.iter_mut()) {
            patch(slot);
        }
    }
    for i in 0..func.allocations.len() {
        let obj = &mut func.allocations[AllocId::from_index(i)];
        if let Some(ref mut ex) = obj.existing {
            patch(ex);
        }
        for field in &mut obj.fields {
            patch(field);
        }
    }
}

/// Replaces all uses of values in `replacements` across instructions, terminators,
/// [`FrameState`](crate::FrameState) slots, and [`VirtualObject`](crate::VirtualObject) fields.
///
/// Transitive chains `a -> b -> c` are resolved to their root representative before rewriting.
pub fn replace_uses<S: BuildHasher>(func: &mut Func, replacements: &HashMap<ValueId, ValueId, S>) {
    if replacements.is_empty() {
        return;
    }
    let (mut map_val, mut id_blk) = (|v| resolve_root(v, replacements), |b| b);
    for b_idx in 0..func.blocks.len() {
        let bid = BlockId::from_index(b_idx);
        for iid in func.blocks[bid].insts.clone() {
            rewrite_op_operands(&mut func.insts[iid].op, &mut map_val);
        }
        rewrite_term(&mut func.blocks[bid].term, &mut map_val, &mut id_blk);
    }
    rewrite_all_frame_states(func, &mut |v| FsValue::Value(resolve_root(v, replacements)));
}

/// Compacts `func.blocks`, `func.insts`, and `func.values` so every arena entry has a live
/// definition and dense indices, dropping blocks where `keep_blocks` is `false`.
pub(crate) fn compact_func(func: &mut Func, keep_blocks: Option<&[bool]>) {
    if func.blocks.get(func.entry).is_none() || needs_no_compaction(func, keep_blocks) {
        return;
    }
    let (mut block_map, mut next_blk) = (vec![None; func.blocks.len()], 0usize);
    for (b_idx, slot) in block_map.iter_mut().enumerate() {
        if keep_blocks.is_none_or(|m| m.get(b_idx).copied().unwrap_or(false)) {
            *slot = Some(BlockId::from_index(next_blk));
            next_blk += 1;
        }
    }
    let (mut new_blocks, mut new_insts, mut new_values) =
        (IndexVec::new(), IndexVec::new(), IndexVec::new());
    let mut val_map = vec![None; func.values.len()];
    for (old_b_idx, &maybe_new_bid) in block_map.iter().enumerate() {
        let Some(new_bid) = maybe_new_bid else {
            continue;
        };
        let old_blk = &func.blocks[BlockId::from_index(old_b_idx)];
        let mut push_val = |old_v: ValueId, def: Def| {
            let d = func.values[old_v];
            let v = new_values.push(ValueData {
                repr: d.repr,
                ty: d.ty,
                def,
            });
            val_map[old_v.index()] = Some(v);
            v
        };
        let params = old_blk
            .params
            .iter()
            .enumerate()
            .map(|(idx, &old_v)| {
                let p_idx = u16::try_from(idx).expect("block parameter count exceeds u16::MAX");
                push_val(old_v, Def::Param(new_bid, p_idx))
            })
            .collect();
        let insts = old_blk
            .insts
            .iter()
            .map(|&old_iid| {
                let old = &func.insts[old_iid];
                let id = new_insts.push(Inst {
                    op: old.op.clone(),
                    result: None,
                    fs: old.fs,
                });
                new_insts[id].result = old.result.map(|old_v| push_val(old_v, Def::Inst(id)));
                id
            })
            .collect();
        new_blocks.push(Block {
            params,
            insts,
            term: old_blk.term.clone(),
        });
    }
    remap_compacted_refs(func, &mut new_blocks, &mut new_insts, &block_map, &val_map);
    func.entry = block_map[func.entry.index()].unwrap_or(BlockId::new(0));
    func.osr_entry = func.osr_entry.and_then(|(b, off)| {
        block_map
            .get(b.index())
            .copied()
            .flatten()
            .map(|nb| (nb, off))
    });
    (func.blocks, func.insts, func.values) = (new_blocks, new_insts, new_values);
}

fn needs_no_compaction(func: &Func, keep_blocks: Option<&[bool]>) -> bool {
    if keep_blocks.is_some_and(|mask| mask.iter().any(|&keep| !keep)) {
        return false;
    }
    let (mut insts, mut vals) = (0usize, 0usize);
    for (bid, blk) in func.blocks.iter_enumerated() {
        for (idx, &p) in blk.params.iter().enumerate() {
            let exp = u16::try_from(idx).ok().map(|i| Def::Param(bid, i));
            if func.values.get(p).map(|d| d.def) != exp {
                return false;
            }
            vals += 1;
        }
        insts += blk.insts.len();
        vals += blk
            .insts
            .iter()
            .filter(|&&i| func.insts[i].result.is_some())
            .count();
    }
    insts == func.insts.len() && vals == func.values.len()
}

fn remap_compacted_refs(
    func: &mut Func,
    new_blocks: &mut IndexVec<BlockId, Block>,
    new_insts: &mut IndexVec<InstId, Inst>,
    block_map: &[Option<BlockId>],
    val_map: &[Option<ValueId>],
) {
    let mut map_val =
        |v: ValueId| val_map[v.index()].expect("live value missing from compaction map");
    let mut map_blk = |b: BlockId| block_map[b.index()].expect("live edge targets dropped block");
    for i in 0..new_insts.len() {
        rewrite_op_operands(&mut new_insts[InstId::from_index(i)].op, &mut map_val);
    }
    for i in 0..new_blocks.len() {
        rewrite_term(
            &mut new_blocks[BlockId::from_index(i)].term,
            &mut map_val,
            &mut map_blk,
        );
    }
    rewrite_all_frame_states(func, &mut |v| {
        val_map
            .get(v.index())
            .copied()
            .flatten()
            .map_or(FsValue::OptimizedOut, FsValue::Value)
    });
}
